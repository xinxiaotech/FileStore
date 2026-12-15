import type { ReactNode } from 'react'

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
