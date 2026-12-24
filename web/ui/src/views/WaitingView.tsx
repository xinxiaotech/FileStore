import { useState } from 'react'
import { size } from '../format'
import { onlyThere, type Amount, type DropKinds, type Unread, type WaitingAt } from '../model/waiting'
import { Card, Check, Dialog, Kv, Note } from './parts'

const amount = (a: Amount) => `${a.count.toLocaleString()} 份，${size(a.bytes)}`
const total = (w: WaitingAt): Amount => ({ count: w.cache.count + w.surplus.count, bytes: w.cache.bytes + w.surplus.bytes })

/** 为什么要等，两处都用同一句。 */
const WHY = '删一份副本之前，要先确认别的副本还在、内容没坏。'

/** 在等一个存储位置的：各类多少、占着哪里、涉及哪些文件，和“不等了”。 */
export function WaitingDetail({ w, onDrop }: { w: WaitingAt; onDrop: () => void }) {
  const batch = w.batch.cache.count + w.batch.surplus.count
  const kinds: [string, string][] = []
  if (w.cache.count > 0) kinds.push(['到期的缓存副本', amount(w.cache)])
  if (w.surplus.count > 0) kinds.push(['多余的副本', amount(w.surplus)])
  return (
    <div className="stack" style={{ gap: 10 }}>
      <Kv
        label={120}
        rows={[
          ...kinds,
          ['现在占着', w.on.map((o) => `${o.location} ${size(o.bytes)}`).join('、')],
          ['涉及的文件', `${w.fileCount.toLocaleString()} 个`],
        ]}
      />
      {w.files.length > 0 && (
        <details>
          <summary>看看是哪些文件</summary>
          <ul className="note-list">
            {w.files.map((f) => <li key={f} style={{ overflowWrap: 'anywhere' }}>{f}</li>)}
            {w.fileCount > w.files.length && <li className="muted">{`还有 ${(w.fileCount - w.files.length).toLocaleString()} 个没有列出`}</li>}
          </ul>
        </details>
      )}
      {w.withOthers.count > 0 && <span className="muted">{`其中 ${amount(w.withOthers)}，还要等 ${w.others.join('、')} 一起上线。`}</span>}
      {batch > 0 && <div><button type="button" className="btn" onClick={onDrop}>不等了，直接删…</button></div>}
    </div>
  )
}

/** 任务页上这张卡片的 id，别处链到它。 */
export const WAITING_CARD = 'waiting-card'

/** 任务页的卡片：每个在等的存储位置一段。 */
export function WaitingCard({ waiting, onDrop }: { waiting: WaitingAt[]; onDrop: (w: WaitingAt) => void }) {
  return (
    <div id={WAITING_CARD}><Card title="等存储位置上线才能删的副本">
      <div className="stack" style={{ gap: 16 }}>
        <span className="muted">{`${WHY}下面这些要等存储位置上线才能确认，上线之后会自动删除，不用管它们。`}</span>
        {waiting.map((w) => (
          <section key={w.locationId} aria-label={`等 ${w.location} 上线`}>
            <div style={{ fontWeight: 600, marginBottom: 8 }}>{`等 ${w.location} 上线：${amount(total(w))}`}</div>
            <WaitingDetail w={w} onDrop={() => onDrop(w)} />
          </section>
        ))}
      </div>
    </Card></div>
  )
}

/** 任务页的卡片：其他副本读不出来，因而先留着的。不是在等谁上线，要用户看看那些盘。 */
export function UnreadCard({ unread: u }: { unread: Unread }) {
  return (
    <Card title="其他副本读不出来，先留着的副本">
      <div className="stack" style={{ gap: 10 }}>
        <span>{`${u.count.toLocaleString()} 个 object（${size(u.bytes)}）的其他副本读不出来，多余的、到期的副本和等着删的旧文件先留着，不删。`}</span>
        <Kv label={120} rows={[['读不出来的', u.at.map((a) => `${a.location} ${a.count.toLocaleString()} 份`).join('、')]]} />
        {u.tooMany.length > 0 && <Note kind="warn">{`${u.tooMany.join('、')} 上读不出来的太多，暂时不再读那里来确认。`}</Note>}
        <span className="muted">看看那些盘是不是坏了。读出错的过一小时会自动再试，丢了、坏了的过一天；修好之后可以马上做一次完整性检查，读得出来就会接着删。</span>
      </div>
    </Card>
  )
}

/** 存储位置详情里的一块：在等这个存储位置的。 */
export function WaitingHere({ w, onDrop }: { w: WaitingAt; onDrop: () => void }) {
  return (
    <div>
      <div className="label">等它上线才能删的副本</div>
      <div className="muted" style={{ marginBottom: 8 }}>{`${WHY}下面这些要等它上线才能确认，共 ${amount(total(w))}。上线之后会自动删除。`}</div>
      <WaitingDetail w={w} onDrop={onDrop} />
    </div>
  )
}

/** 不等了，直接删：勾选两类，各带份数和大小；说明删完之后多少文件只剩那个存储位置上的副本。 */
export function DeleteWaitingDialog(p: { w: WaitingAt; busy?: boolean; error?: string; onCancel: () => void; onConfirm: (kinds: DropKinds) => void; onForceRemove: () => void }) {
  const { batch, location } = p.w
  const [kinds, setKinds] = useState<DropKinds>({ cache: true, surplus: false })
  const picked = { cache: kinds.cache && batch.cache.count > 0, surplus: kinds.surplus && batch.surplus.count > 0 }
  const only = onlyThere(batch, picked)
  return (
    <Dialog
      title={`不等“${location}”了，直接删`}
      foot={
        <>
          <button type="button" className="btn" onClick={p.onCancel}>取消</button>
          <button type="button" className="btn danger-fill" disabled={p.busy || !(picked.cache || picked.surplus)} onClick={() => p.onConfirm(picked)}>{p.busy ? '正在开始…' : '直接删'}</button>
        </>
      }
    >
      <span>{`适合你知道“${location}”上的数据是好的、只是暂时接不上的时候。它上面的副本不再核对；在线的副本照样先读出来核对，有问题的不删。`}</span>
      <div>
        <Check label="到期的缓存副本" hint={batch.cache.count > 0 ? amount(batch.cache) : '没有'} checked={picked.cache} onChange={batch.cache.count > 0 ? (v) => setKinds({ ...kinds, cache: v }) : undefined} />
        <Check label="多余的副本" hint={batch.surplus.count > 0 ? amount(batch.surplus) : '没有'} checked={picked.surplus} onChange={batch.surplus.count > 0 ? (v) => setKinds({ ...kinds, surplus: v }) : undefined} />
      </div>
      {(picked.cache || picked.surplus) && (
        <div role="status">
          {only > 0
            ? <Note kind="warn">{`删完后，${only.toLocaleString()} 个文件只剩“${location}”上的副本：它上线之前读不到，它要是坏了就找不回来。`}</Note>
            : <Note kind="info">{`删完后，没有文件只剩“${location}”上的副本。`}</Note>}
        </div>
      )}
      <span className="muted">{`只删现在列出的这一批，之后新出现的照常等。文件过了宽限期才真的删：到时候“${location}”还离线，也照删；那时别处已经没有副本的记录了（比如移除了“${location}”），就不删，重新算作副本。`}</span>
      <span>{`“${location}”已经坏了、找不回来的话，不要在这里删，应当移除它：`}<button type="button" className="btn small" onClick={p.onForceRemove}>去移除它</button></span>
      {p.error && <Note kind="bad">{p.error}</Note>}
    </Dialog>
  )
}
