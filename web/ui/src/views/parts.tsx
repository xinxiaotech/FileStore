import { useEffect, useId, useRef, useState, type ReactNode } from 'react'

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

export function Note({ kind, children }: { kind: 'info' | 'warn' | 'bad'; children: ReactNode }) {
  return (
    <div className={`note ${kind}`}>
      <i aria-hidden="true" />
      <div>{children}</div>
    </div>
  )
}

export function Bar({ percent, tone }: { percent: number; tone?: 'warn' | 'off' }) {
  return (
    <div className={`bar ${tone ?? ''}`} role="img" aria-label={`已用 ${Math.round(percent)}%`}>
      <b style={{ width: `${Math.max(0, Math.min(100, percent))}%` }} />
    </div>
  )
}

export function Card({ title, right, children }: { title?: ReactNode; right?: ReactNode; children: ReactNode }) {
  return (
    <section className="card">
      {(title || right) && (
        <div className="card-head">
          <h2>{title}</h2>
          <div className="row">{right}</div>
        </div>
      )}
      {children}
    </section>
  )
}

/** 设计里写了、但后端还没做或还没定的部分的标记。整合进真实界面时按 grep 找出来逐个去掉。 */
export function Pending({ children }: { children: ReactNode }) {
  return <Chip kind="warn">{children}</Chip>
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
  mono?: boolean
  onChange?: (v: string) => void
  placeholder?: string
}) {
  return (
    <label className="field">
      <span>{p.label}</span>
      <input
        type="text"
        value={p.value}
        placeholder={p.placeholder}
        className={p.mono ? 'mono' : undefined}
        onChange={(e) => p.onChange?.(e.target.value)}
        readOnly={!p.onChange}
      />
      {p.hint && <small className="hint">{p.hint}</small>}
    </label>
  )
}

export function Check(p: { label: ReactNode; hint?: ReactNode; checked: boolean; onChange?: (v: boolean) => void }) {
  return (
    <label className="check">
      <input type="checkbox" checked={p.checked} onChange={(e) => p.onChange?.(e.target.checked)} />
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
      <select value={p.value} onChange={(e) => p.onChange?.(e.target.value)}>
        {p.options.map((o) => (
          <option key={o.value} value={o.value}>{o.label}</option>
        ))}
      </select>
      {p.hint && <small className="hint">{p.hint}</small>}
    </label>
  )
}

export function Stat({ label, value, chip }: { label: string; value: ReactNode; chip?: ReactNode }) {
  return (
    <section className="card stat">
      <div className="muted">{label}</div>
      <div className="stat-value">{value}</div>
      {chip}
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

/** 对话框的外壳：标题、可选标签、正文和底部按钮。遮罩和定位由使用它的地方负责。 */
export function Dialog({ title, tag, foot, children }: { title: string; tag?: ReactNode; foot: ReactNode; children: ReactNode }) {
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
        <div className="dialog-foot">{foot}</div>
      </section>
    </div>
  )
}

/**
 * 词旁边的小“i”：点一下（键盘聚焦后按回车、触屏点按）展开一段说明，再点一下、按 Esc、点别处或焦点移走就收起；
 * 鼠标移上去也会展开。用来解释界面里的状态词，不要只靠浏览器自带的悬停提示（触屏和键盘看不到）。
 * align：说明框靠左对齐还是靠右对齐，按这个小“i”在页面里的位置选，免得伸出屏幕。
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
      {open && <span id={id} role="note" className={`tippop ${align}`}>{children}</span>}
    </span>
  )
}
