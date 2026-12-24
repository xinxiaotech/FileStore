import { size, span } from '../format'
import type { LocationInfo } from '../model/location'
import { rangeText, type BenchmarkResult } from '../model/benchmark'
import type { LocationsViewProps } from './LocationsView'
import { Bar, Dialog, InfoTip, Note, Pending } from './parts'

const MiB = 1024 ** 2

function Result({ r, now }: { r: BenchmarkResult; now: number }) {
  const rows = [
    ['大文件写入', `${rangeText(r.write, MiB)} MiB/s`],
    ['大文件读取', `${rangeText(r.read, MiB)} MiB/s`],
    ['写小文件', `每秒 ${rangeText(r.smallWrite)} 个`],
    ['读小文件', `每个 ${rangeText(r.smallReadMs)} 毫秒`],
  ]
  return (
    <div>
      <div style={{ marginBottom: 8 }}>{r.verdict}</div>
      <dl className="kv">
        {rows.map(([k, v]) => (
          <div key={k} style={{ display: 'contents' }}><dt>{k}</dt><dd>{v}</dd></div>
        ))}
      </dl>
      <div className="muted" style={{ marginTop: 8 }}>{`上次测速：${span(Math.max(0, now - r.at))}前，大约的数字`}</div>
      {r.notes.map((n) => <div key={n} className="muted">{n}</div>)}
    </div>
  )
}

/** 存储位置详情里的测速：上次的结果，正在测的进度，开始和取消。 */
export function BenchmarkSection({ l, now, onAction }: { l: LocationInfo; now: number } & Pick<LocationsViewProps, 'onAction'>) {
  const s = l.benchmark
  return (
    <div>
      <div className="label">测速 <InfoTip label="测速">直接在这里写、读一些临时数据，测几轮，一个接一个地读写，写都等到落盘。小文件每个 4 KiB。数字随盘的状态变化，只看大概；别的程序正在用这块盘也会变慢。</InfoTip></div>
      {s == null ? <Pending state="未实现" /> : (
        <div className="stack" style={{ gap: 10 }}>
          {s.last && <Result r={s.last} now={now} />}
          {s.running ? (
            <div>
              {!s.running.queued && <Bar percent={s.running.total > 0 ? (s.running.done / s.running.total) * 100 : 0} label="已测" />}
              <div className="row" style={{ marginTop: 6 }}>
                <span className="muted" role="status">
                  {s.running.queued ? '排着：等别的存储位置测完' : s.running.cancelling ? '正在停下、清理' : s.running.paused ? '已暂停，在任务页继续' : '正在测，一般不到一分钟'}
                </span>
                <button type="button" className="btn small" disabled={s.running.cancelling} onClick={() => onAction('cancel-benchmark', l)}>取消测速</button>
              </div>
            </div>
          ) : (
            <div>
              <button type="button" className="btn small" disabled={s.blocked != null} onClick={() => onAction('benchmark', l)}>{s.last ? '再测一次' : '测速'}</button>
              <div className="muted" style={{ marginTop: 6 }}>
                {s.blocked != null ? `现在不能测：${s.blocked}。` : `最多写入约 ${size(s.maxBytes)} 临时数据再读出来，一般不到一分钟，测完删掉。`}
              </div>
            </div>
          )}
        </div>
      )}
    </div>
  )
}

/** 在网络上的存储位置：开始之前说明占用多少流量。 */
export function BenchmarkDialog(p: { l: LocationInfo; maxBytes: number; onCancel: () => void; onConfirm: () => void }) {
  return (
    <Dialog
      title={`测“${p.l.name}”的速度`}
      foot={
        <>
          <button type="button" className="btn" onClick={p.onCancel}>取消</button>
          <button type="button" className="btn primary" onClick={p.onConfirm}>开始测速</button>
        </>
      }
    >
      <Note kind="warn">{`它在网络上，或者可能在：最多会写入约 ${size(p.maxBytes)}，再读出约 ${size(p.maxBytes)}，占用流量，可能按次计费。`}</Note>
      <p className="muted" style={{ margin: 0 }}>一般不到一分钟，网络慢时会久一些；测完删掉临时数据，中途可以取消。</p>
    </Dialog>
  )
}
