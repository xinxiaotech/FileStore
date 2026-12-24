import { useEffect, useId, useLayoutEffect, useRef, useState, type ReactNode } from 'react'
import type { Count } from '../model/policy'
import { DURATION_UNIT_LABEL, SIZE_UNITS, type Duration, type DurationUnit, type Reserve, type SizeUnit, type SizeValue } from '../model/units'

export type Kind = 'ok' | 'warn' | 'bad' | 'info' | 'mute'

/** 状态标签：文字加不同形状的标记，不只靠颜色区分。 */
export function Chip({ kind, children }: { kind: Kind; children: ReactNode }) {
  return (
    <span className={`chip ${kind}`}>
      <i aria-hidden="true" />
      {children}
    </span>
  )
}

/**
 * 标签（键=值）。标签是数据不是状态，所以不带状态标签的形状标记。
 * rule：规则打的，后面加一个小“规则”。
 */
/**
 * 一个标签（存储位置的或文件的）：键浅色、值正常，中间一条细线，不写等号。
 * 选择器和文件标签条件是条件，照常写成“键=值”的文字，不用它，免得标签和条件长得一样。
 */
export function TagChip({ k, v, rule }: { k: string; v?: string; rule?: boolean }) {
  return (
    <span className="tag">
      <span className={v ? 'tag-k' : undefined}>{k}</span>
      {v && <span className="tag-v">{v}</span>}
      {rule && <span className="tag-src">规则</span>}
    </span>
  )
}

export function Note({ kind, children }: { kind: 'info' | 'warn' | 'bad'; children: ReactNode }) {
  return (
    <div className={`note ${kind}`}>
      <i aria-hidden="true" />
      <div>{children}</div>
    </div>
  )
}

export function Bar({ percent, tone, label = '已用' }: { percent: number; tone?: 'warn' | 'off'; label?: string }) {
  return (
    <div className={`bar ${tone ?? ''}`} role="img" aria-label={`${label} ${Math.round(percent)}%`}>
      <b style={{ width: `${Math.max(0, Math.min(100, percent))}%` }} />
    </div>
  )
}

/** 卡片。foot：底部的按钮；并排的卡片一样高，按钮都贴着底边。 */
export function Card({ title, right, foot, children }: { title?: ReactNode; right?: ReactNode; foot?: ReactNode; children: ReactNode }) {
  return (
    <section className="card">
      {(title || right) && (
        <div className="card-head">
          <h2>{title}</h2>
          <div className="row">{right}</div>
        </div>
      )}
      {children}
      {foot && <div className="card-foot">{foot}</div>}
    </section>
  )
}

/** 设计里写了、但后端还没做或还没定的部分的标记。整合进真实界面时按 grep 找出来逐个去掉。 */
/**
 * 设计期的状态，只在界面还没定稿时出现，样式和运行时的状态区分开（虚线框、灰字）：
 * 未实现：设计好了，还没做；待设计：还没有设计；待决定：等项目所有者决定。children 是补充说明，可省。
 */
export type PendingState = '未实现' | '待设计' | '待决定'

export function Pending({ state, children }: { state: PendingState; children?: ReactNode }) {
  return <span className="chip pending">{state}{children ? <>：{children}</> : null}</span>
}

/** 说明框显示后量一下（窗口变宽变窄时重新量）：伸出窗口左右边缘时，往回挪到窗口里，窄屏上不能撑出横向滚动。 */
function useInsideWindow(on: boolean) {
  const [shift, setShift] = useState(0)
  const box = useRef<HTMLSpanElement>(null)
  useLayoutEffect(() => {
    if (!on) return
    const place = () => {
      const el = box.current
      if (!el?.offsetParent) return
      // 按没有挪动时的位置算。
      const left = el.offsetParent.getBoundingClientRect().left + el.offsetLeft - (parseFloat(el.style.marginLeft) || 0)
      const over = left + el.offsetWidth - (document.documentElement.clientWidth - 8)
      setShift(over > 0 ? Math.max(8 - left, -over) : Math.max(8 - left, 0))
    }
    place()
    window.addEventListener('resize', place)
    return () => {
      window.removeEventListener('resize', place)
      setShift(0)
    }
  }, [on])
  // 用外边距挪，靠左、靠右对齐的都要能动，所以两边都写；用 transform 挪的话，Chromium 仍按原来的位置算横向溢出。
  return [box, shift ? { marginLeft: shift, marginRight: -shift } : undefined] as const
}

/**
 * 悬停说明：鼠标移到里面的元素上或键盘聚焦到它时立即显示一个深色说明框，和文件格子上的一样；
 * 不用浏览器自带的悬停提示（有延迟，键盘聚焦时不显示）。触屏没有悬停，里面的元素应当点了能看到同样的内容。
 * 说明框一直在页面里（不显示时隐藏）；children 拿到它的 id，放到可聚焦元素的 aria-describedby 上，读屏软件会作为描述读出。
 */
export function HoverTip({ tip, children }: { tip: ReactNode; children: (describedBy: string) => ReactNode }) {
  const [on, setOn] = useState(false)
  const [box, style] = useInsideWindow(on)
  const id = useId()
  const hide = () => setOn(false)
  return (
    <span
      className="hovertip-wrap"
      onPointerEnter={(e) => e.pointerType === 'mouse' && setOn(true)}
      onPointerLeave={hide}
      onFocus={() => setOn(true)}
      onBlur={hide}
    >
      {children(id)}
      <span id={id} ref={box} role="tooltip" className="hovertip" hidden={!on} style={style}>{tip}</span>
    </span>
  )
}

/** 给看界面的人的设计说明（例如“这个表单由驱动声明的配置项生成”），不是给用户的提示。 */
export function DesignNote({ children }: { children: ReactNode }) {
  return <div className="design-note">设计说明：{children}</div>
}

export function Kv({ rows, label = 120 }: { rows: [ReactNode, ReactNode][]; label?: number }) {
  return (
    <dl className="kv" style={{ gridTemplateColumns: `${label}px minmax(0, 1fr)` }}>
      {rows.map(([k, v], i) => (
        <div key={i} style={{ display: 'contents' }}>
          <dt>{k}</dt>
          <dd>{v}</dd>
        </div>
      ))}
    </dl>
  )
}

export function Field(p: {
  label: string
  value: string
  hint?: ReactNode
  /** 填的有什么不对，写在下面。 */
  error?: string | null
  mono?: boolean
  onChange?: (v: string) => void
  placeholder?: string
  /** 密钥：不显示填了什么，浏览器也不记。 */
  secret?: boolean
}) {
  return (
    <label className="field">
      <span>{p.label}</span>
      <input
        type={p.secret ? 'password' : 'text'}
        autoComplete={p.secret ? 'new-password' : undefined}
        value={p.value}
        placeholder={p.placeholder}
        className={p.mono ? 'mono' : undefined}
        onChange={(e) => p.onChange?.(e.target.value)}
        readOnly={!p.onChange}
        aria-invalid={p.error ? true : undefined}
      />
      {p.error && <small className="hint bad">{p.error}</small>}
      {p.hint && <small className="hint">{p.hint}</small>}
    </label>
  )
}

/**
 * 填份数：一个框分两段，前一段是数字，后一段是“全部”，选中的一段高亮。
 * 点数字那段或在里面输入就是按数字；选了“全部”时数字留在框里，再点回来时恢复它。
 * 数字框里暂时不是合法的数（例如清空了正在改）时不回报，离开时恢复成当前的值。
 */
/** 份数：一个数，allowAll 时另有“全部”（默认有）。 */
export function CountField(p: { label: string; value: Count; min: number; allowAll?: boolean; onChange?: (v: Count) => void; hint?: ReactNode }) {
  const id = useId()
  const all = p.value === 'all'
  const fallback = Math.max(p.min, 1)
  const [text, setText] = useState(all ? String(fallback) : String(p.value))
  const parse = (t: string) => (/^\d+$/.test(t) && Number(t) >= p.min ? Number(t) : undefined)
  // 外面换了值（例如换了一条在编辑的绑定）时跟着显示新值；正在输入、还不合法时显示输入的内容。
  const shown = all || parse(text) === undefined || parse(text) === p.value ? text : String(p.value)
  const toNumber = () => { if (all) p.onChange?.(parse(text) ?? fallback) }
  return (
    <div className="count-field">
      <label htmlFor={id}>{p.label}</label>
      <div className="count">
        <span className={all ? 'seg' : 'seg on'} onClick={toNumber}>
          <input
            id={id}
            type="number"
            inputMode="numeric"
            min={p.min}
            step={1}
            value={shown}
            readOnly={!p.onChange}
            onChange={(e) => {
              setText(e.target.value)
              const n = parse(e.target.value)
              if (n !== undefined) p.onChange?.(n)
            }}
            onBlur={() => { if (parse(text) === undefined) setText(all ? String(fallback) : String(p.value)) }}
          />
          份
        </span>
        {p.allowAll !== false && (
          <button type="button" className={all ? 'seg on' : 'seg'} aria-pressed={all} disabled={!p.onChange} onClick={() => p.onChange?.(all ? (parse(text) ?? fallback) : 'all')}>
            全部
          </button>
        )}
      </div>
      {p.hint && <small className="hint">{p.hint}</small>}
    </div>
  )
}

/** 数字框：空表示没填（null）。 */
export function NumberBox(p: { value: number | null; onChange?: (v: number | null) => void; label: string; width?: number; min?: number }) {
  return (
    <input
      type="number"
      inputMode="decimal"
      min={p.min ?? 0}
      aria-label={p.label}
      className="num-box"
      style={{ width: p.width ?? 80 }}
      value={p.value ?? ''}
      readOnly={!p.onChange}
      onChange={(e) => p.onChange?.(e.target.value === '' ? null : Number(e.target.value))}
    />
  )
}

/** 字段的外框：标题、一行控件、说明。用在由几个小控件拼成的字段上。 */
function Compound(p: { label: string; hint?: ReactNode; children: ReactNode }) {
  return (
    <div className="field compound" role="group" aria-label={p.label}>
      <span>{p.label}</span>
      <div className="compound-row">{p.children}</div>
      {p.hint && <small className="hint">{p.hint}</small>}
    </div>
  )
}

/** 时长：数字加单位（分钟、小时、天）。 */
export function DurationField(p: { label: string; value: Duration; onChange?: (v: Duration) => void; hint?: ReactNode }) {
  return (
    <Compound label={p.label} hint={p.hint}>
      <NumberBox label={`${p.label}的数值`} value={p.value.value} onChange={p.onChange && ((v) => p.onChange?.({ ...p.value, value: v }))} />
      <select aria-label={`${p.label}的单位`} value={p.value.unit} disabled={!p.onChange} onChange={(e) => p.onChange?.({ ...p.value, unit: e.target.value as DurationUnit })}>
        {(Object.keys(DURATION_UNIT_LABEL) as DurationUnit[]).map((u) => <option key={u} value={u}>{DURATION_UNIT_LABEL[u]}</option>)}
      </select>
    </Compound>
  )
}

function SizeInputs(p: { label: string; value: SizeValue; onChange?: (v: SizeValue) => void }) {
  return (
    <>
      <NumberBox label={`${p.label}的数值`} value={p.value.value} onChange={p.onChange && ((v) => p.onChange?.({ ...p.value, value: v }))} />
      <select aria-label={`${p.label}的单位`} value={p.value.unit} disabled={!p.onChange} onChange={(e) => p.onChange?.({ ...p.value, unit: e.target.value as SizeUnit })}>
        {SIZE_UNITS.map((u) => <option key={u} value={u}>{u}</option>)}
      </select>
    </>
  )
}

/** 大小：数字加单位（MiB、GiB、TiB）。 */
export function SizeField(p: { label: string; value: SizeValue; onChange?: (v: SizeValue) => void; hint?: ReactNode }) {
  return (
    <Compound label={p.label} hint={p.hint}>
      <SizeInputs label={p.label} value={p.value} onChange={p.onChange} />
    </Compound>
  )
}

/** 保留空间：“[数][单位] 或总空间的 [比例]%”，两者取较大者，都可以留空。整个文件系统的设置和单个存储位置都用它。 */
export function ReserveField(p: { label: string; value: Reserve; onChange?: (v: Reserve) => void; hint?: ReactNode }) {
  return (
    <Compound label={p.label} hint={p.hint ?? '绝对值和比例都写时取较大者；只用一种就把另一种留空。填 0 表示不保留。'}>
      <SizeInputs label={p.label} value={p.value.size} onChange={p.onChange && ((v) => p.onChange?.({ ...p.value, size: v }))} />
      <span>或总空间的</span>
      <NumberBox label={`${p.label}的比例`} width={64} value={p.value.percent} onChange={p.onChange && ((v) => p.onChange?.({ ...p.value, percent: v }))} />
      <span>%</span>
    </Compound>
  )
}

/** 判定离线的阈值：连续失败几次，且持续几秒，两个条件都满足才算离线。 */
export function OfflineThresholdField(p: { value: { failures: number | null; seconds: number | null }; onChange?: (v: { failures: number | null; seconds: number | null }) => void; hint?: ReactNode }) {
  return (
    <Compound label="判定离线的阈值" hint={p.hint}>
      <span>连续失败</span>
      <NumberBox label="连续失败的次数" width={64} min={1} value={p.value.failures} onChange={p.onChange && ((v) => p.onChange?.({ ...p.value, failures: v }))} />
      <span>次，且持续</span>
      <NumberBox label="持续的秒数" width={72} value={p.value.seconds} onChange={p.onChange && ((v) => p.onChange?.({ ...p.value, seconds: v }))} />
      <span>秒</span>
    </Compound>
  )
}

export function Check(p: { label: ReactNode; hint?: ReactNode; checked: boolean; onChange?: (v: boolean) => void }) {
  return (
    <label className="check">
      <input type="checkbox" checked={p.checked} disabled={!p.onChange} onChange={(e) => p.onChange?.(e.target.checked)} />
      <span>
        {p.label}
        {p.hint && <small className="hint">{p.hint}</small>}
      </span>
    </label>
  )
}

export function Select(p: { label: string; value: string; options: { value: string; label: string }[]; onChange?: (v: string) => void; hint?: ReactNode }) {
  return (
    <label className="field">
      <span>{p.label}</span>
      <select value={p.value} disabled={!p.onChange} onChange={(e) => p.onChange?.(e.target.value)}>
        {p.options.map((o) => (
          <option key={o.value} value={o.value}>{o.label}</option>
        ))}
      </select>
      {p.hint && <small className="hint">{p.hint}</small>}
    </label>
  )
}

/** 页面或卡片的数据还在路上。 */
export function Loading({ what }: { what: string }) {
  return <div className="card loading muted" role="status">{`正在读取${what}…`}</div>
}

/** 读数据失败：说明读的是什么、服务端给的原因，可以重试。 */
export function LoadFailed({ what, error, onRetry }: { what: string; error: string; onRetry: () => void }) {
  return (
    <div className="card" role="alert">
      <Note kind="bad">
        <b>{`读取${what}失败：`}</b>{error}
        <div style={{ marginTop: 8 }}><button type="button" className="btn small" onClick={onRetry}>重试</button></div>
      </Note>
    </div>
  )
}

export function Stat({ label, value, chip }: { label: ReactNode; value: ReactNode; chip?: ReactNode }) {
  return (
    <section className="card stat">
      <div className="muted">{label}</div>
      <div className="stat-value">{value}</div>
      <div>{chip}</div>
    </section>
  )
}

export function PageHead({ title, lead, children }: { title: string; lead: ReactNode; children?: ReactNode }) {
  return (
    <header className="page-head">
      <div>
        <h1>{title}</h1>
        <p className="lead">{lead}</p>
      </div>
      <div className="row">{children}</div>
    </header>
  )
}

/**
 * 对话框的外壳：标题、可选标签、正文和底部按钮。遮罩和定位由使用它的地方负责。
 * error：上次没有做成的原因，写在按钮上面；why：按钮为什么现在点不了，写在按钮旁边。
 */
export function Dialog({ title, tag, foot, error, why, children }: { title: string; tag?: ReactNode; foot: ReactNode; error?: string; why?: string | null; children: ReactNode }) {
  return (
    <div className="fs">
      <section className="dialog" role="dialog" aria-label={title}>
        <div className="dialog-body">
          <div className="row" style={{ justifyContent: 'space-between', flexWrap: 'nowrap' }}>
            <h2 style={{ fontSize: 16 }}>{title}</h2>
            {tag}
          </div>
          {children}
        </div>
        {error && <div className="dialog-error" role="alert"><Note kind="bad">{error}</Note></div>}
        <div className="dialog-foot">
          {why && <small className="muted why">{why}</small>}
          {foot}
        </div>
      </section>
    </div>
  )
}

/**
 * 词旁边的小“i”：点一下（键盘聚焦后按回车、触屏点按）展开一段说明，再点一下、按 Esc、点别处或焦点移走就收起；
 * 鼠标移上去也会展开。用来解释界面里的状态词，不要只靠浏览器自带的悬停提示（触屏和键盘看不到）。
 * align：说明框靠左对齐还是靠右对齐，按这个小“i”在页面里的位置选；还是伸出屏幕时往回挪。
 */
export function InfoTip({ label, align = 'left', defaultOpen = false, children }: { label: string; align?: 'left' | 'right'; defaultOpen?: boolean; children: ReactNode }) {
  const [pinned, setPinned] = useState(defaultOpen)
  const [hover, setHover] = useState(false)
  const box = useRef<HTMLSpanElement>(null)
  const id = useId()
  useEffect(() => {
    if (!pinned) return
    const away = (e: PointerEvent) => { if (!box.current?.contains(e.target as Node)) setPinned(false) }
    document.addEventListener('pointerdown', away)
    return () => document.removeEventListener('pointerdown', away)
  }, [pinned])
  const open = pinned || hover
  const [tip, style] = useInsideWindow(open)
  return (
    <span
      className="infotip"
      ref={box}
      onPointerEnter={(e) => e.pointerType === 'mouse' && setHover(true)}
      onPointerLeave={() => setHover(false)}
      onKeyDown={(e) => { if (e.key === 'Escape') { setPinned(false); setHover(false) } }}
      onBlur={(e) => { if (!e.currentTarget.contains(e.relatedTarget as Node | null)) setPinned(false) }}
    >
      <button type="button" aria-label={`说明：${label}`} aria-expanded={open} aria-controls={id} onClick={() => setPinned((p) => !p)}>i</button>
      {open && <span id={id} ref={tip} style={style} role="note" className={`tippop ${align}`}>{children}</span>}
    </span>
  )
}
