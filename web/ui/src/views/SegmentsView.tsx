import { useState } from 'react'
import { size } from '../format'
import { isDamaged, SEGMENT_ORDERS, SEGMENT_STATE, segmentsTotal, sortSegments, type SegmentInfo, type SegmentOrder } from '../model/segments'
import { Card, Chip, InfoTip, Note, PageHead, Select } from './parts'

/** 一次多列这么多个：几 TiB 的盘上有几千个。 */
const STEP = 100

/** 分成几段：在用的、用不着的、其余的（文件开头、目录和删除记录）。 */
function UseBar({ bytes, live, unused }: { bytes: number; live: number; unused: number }) {
  const pct = (n: number) => (bytes > 0 ? Math.min(100, (n / bytes) * 100) : 0)
  return (
    <div className="bar space" role="img" aria-label={`在用的占 ${Math.round(pct(live))}%，用不着的占 ${Math.round(pct(unused))}%`}>
      <b style={{ width: `${pct(live)}%`, minWidth: live > 0 ? 3 : 0 }} />
      <b className="deleted" style={{ width: `${pct(unused)}%`, minWidth: unused > 0 ? 3 : 0 }} />
    </div>
  )
}

function Damaged({ list }: { list: SegmentInfo[] }) {
  const whole = list.filter((s) => s.state === 'unreadable').length
  return (
    <Note kind="bad">
      <b>{`有 ${list.length.toLocaleString()} 个段文件有坏的地方`}</b>
      {whole > 0 && `，其中 ${whole.toLocaleString()} 个整个读不懂`}
      。坏的地方里的 object 这里可能读不到了，其余的不受影响。系统不合并也不删除这些文件。
      <ol style={{ margin: '8px 0 0', paddingLeft: 20 }}>
        <li>设备读不出来的，先看盘、线、读卡器；能读了之后把这个存储位置下线再上线，会重新读一遍。</li>
        <li>到任务页检查一遍，看少了、坏了哪些 object；别处有好的副本的，可以补回来。</li>
        <li>还是读不出来，就排空这个存储位置，换一块盘。</li>
      </ol>
    </Note>
  )
}

/** 一个存储位置的段文件，只看不改：总览、坏了的、一个个列出来。 */
export function SegmentsView({ location, segments, onBack }: { location: string; segments: SegmentInfo[]; onBack: () => void }) {
  const [order, setOrder] = useState<SegmentOrder>('attention')
  const [shown, setShown] = useState(STEP)
  const t = segmentsTotal(segments)
  const rest = Math.max(0, t.bytes - t.live - t.unused)
  const rows = sortSegments(segments, order)
  return (
    <div className="fs">
      <PageHead title={`“${location}”的段文件`} lead="很多 object 依次写进一个大文件，写满再换下一个，这种文件叫段文件。这里只看，不改动。">
        <button type="button" className="btn" onClick={onBack}>回到存储位置</button>
      </PageHead>
      {segments.length === 0 ? (
        <Card><p style={{ margin: 0 }}>还没有段文件。往这个存储位置写入数据之后才有。</p></Card>
      ) : (
        <div className="stack">
          {t.damaged > 0 && <Damaged list={segments.filter(isDamaged)} />}
          <Card title="总览">
            <div className="space-use">
              <div className="space-main">{`${t.count.toLocaleString()} 个段文件，共 `}<b>{size(t.bytes)}</b>{`，${t.objects.toLocaleString()} 个 object 在用`}{t.unreadable > 0 && `（${t.unreadable.toLocaleString()} 个整个读不懂的，大小和内容都不知道，没有算进去）`}</div>
              <UseBar bytes={t.bytes} live={t.live} unused={t.unused} />
              <div className="muted space-parts">
                <span className="space-part"><i className="sw space-here" aria-hidden="true" />{`在用的 ${size(t.live)}`}</span>
                <span className="space-part"><i className="sw space-deleted" aria-hidden="true" />{`用不着的 ${size(t.unused)}`}</span>
                {rest > 0 && <span className="space-part"><i className="sw space-free" aria-hidden="true" />{`目录、删除记录等 ${size(rest)}`}</span>}
              </div>
            </div>
            <p className="muted" style={{ margin: '10px 0 0' }}>用不着的是删掉了的 object、没写完的一段和以前的目录，合并之后腾出来；有坏的地方的、暂不合并的除外。</p>
            {t.damaged === 0 && <p className="muted" style={{ margin: '6px 0 0' }}>没有发现读不出来、认不出来的段文件。这是接入和合并时看到的；object 的内容有没有坏，要检查过才知道。</p>}
          </Card>
          <Card title="每个段文件" right={<Select label="排序" value={order} options={SEGMENT_ORDERS} onChange={(v) => setOrder(v as SegmentOrder)} />}>
            <div className="table-wrap">
              <table className="narrow">
                <thead>
                  <tr>
                    <th>文件</th>
                    <th>状态 <InfoTip label="状态">“等待合并”是用不着的够多了，后台会合并。“暂不合并”是里面有写过两次的 object，别的段文件读得出来之前分不清哪一份算数。</InfoTip></th>
                    <th className="num">大小</th>
                    <th className="num">在用的 object</th>
                    <th>使用情况</th>
                  </tr>
                </thead>
                <tbody>
                  {rows.slice(0, shown).map((s) => (
                    <tr key={s.name}>
                      <td><span className="mono" style={{ overflowWrap: 'anywhere' }}>{s.name}</span>{s.why && <div className="muted" style={{ marginTop: 4 }}>{s.why}</div>}</td>
                      <td data-label="状态"><Chip kind={SEGMENT_STATE[s.state].kind}>{SEGMENT_STATE[s.state].label}</Chip></td>
                      <td className="num" data-label="大小">{s.bytes == null ? <span className="muted">不知道</span> : size(s.bytes)}</td>
                      <td className="num" data-label="在用的 object">{s.bytes == null ? <span className="muted">不知道</span> : s.objects.toLocaleString()}</td>
                      <td data-label="使用情况" style={{ minWidth: 180 }}>
                        {s.bytes == null ? <span className="muted">不知道</span> : (
                          <div className="space-use">
                            <UseBar bytes={s.bytes} live={s.liveBytes} unused={s.unusedBytes} />
                            <div className="muted">{`在用 ${size(s.liveBytes)}`}{s.unusedBytes > 0 && `，用不着 ${size(s.unusedBytes)}`}</div>
                          </div>
                        )}
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
            {rows.length > shown && <div className="row" style={{ marginTop: 12 }}><button type="button" className="btn small" onClick={() => setShown(shown + STEP)}>{`再列 ${Math.min(STEP, rows.length - shown)} 个`}</button><span className="muted">{`列出了 ${shown.toLocaleString()} 个，一共 ${rows.length.toLocaleString()} 个`}</span></div>}
          </Card>
        </div>
      )}
    </div>
  )
}
