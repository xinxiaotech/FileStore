import type { ReactNode } from 'react'
import { daemon, filesystem, nav } from '../fixtures/shell'
import type { DaemonInfo, PageId } from '../model/shell'
import { AppShell, type AppShellProps } from '../views/AppShell'

/** 把页面放进外框，并在底部记下“触发了什么”。视图本身不含逻辑，这里的状态只是让按钮有反应。 */
export function Framed({ active, badges, daemon: dm = daemon, children, last, shell }: { active: PageId; badges?: Partial<Record<PageId, number>>; daemon?: DaemonInfo; children: ReactNode; last: string; shell?: Partial<AppShellProps> }) {
  return (
    <AppShell fs={filesystem} nav={nav(badges)} active={active} daemon={dm} onNavigate={() => {}} {...shell}>
      {children}
      <p className="muted" style={{ marginTop: 12 }}>触发：{last || '（点一个按钮试试）'}</p>
    </AppShell>
  )
}
