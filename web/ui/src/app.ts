import { createContext, useContext } from 'react'
import type { Status } from './api/status'
import { AUTO_BACK_STUCK_TEXT, autoBackSoon, reserveHit, type LocationInfo } from './model/location'
import type { AttentionItem } from './model/overview'
import { shortSpan, size, span } from './format'

/** 各页面共用的东西：整体状态、存储位置（外框每隔几秒重读）、当前时间、报告操作结果。 */
export interface App {
  status: Status
  locations: LocationInfo[]
  /** 当前时间（毫秒）；视图不读时钟，由页面传进去。 */
  now: number
  /** 在页面顶部报告操作结果：成功的几秒后自己消失，失败的留着直到关掉。 */
  notify: (kind: 'ok' | 'bad', text: string) => void
  /** 做了会改变状态或存储位置的操作之后，立即重读它们。 */
  reload: () => void
}

export const AppContext = createContext<App | null>(null)

export function useApp(): App {
  const app = useContext(AppContext)
  if (!app) throw new Error('useApp 要在外框里面用')
  return app
}

/**
 * 换页时顺便交代的一件事（例如从概览点“上传文件”：到文件页并打开文件选择）。
 * 目标页面挂载时取走，只生效一次。
 */
export type Intent = 'upload' | 'add-location' | 'backup'
let pending: Intent | undefined
export const setIntent = (i: Intent) => {
  pending = i
}
export function takeIntent(i: Intent): boolean {
  if (pending !== i) return false
  pending = undefined
  return true
}

/** 放置设置里需要用户改的：还点名着已经移除的存储位置。概览页列出，导航上计在放置策略页。 */
export function policyAttention(status: Status): AttentionItem[] {
  const out: AttentionItem[] = []
  if (status.namedRemoved.length > 0) {
    out.push({ level: 'warn', title: '有设置点名了已经移除的存储位置', detail: `${status.namedRemoved.join('；')}：预期位置里点名它的条目，剩下的凑得满份数的照常算达成，凑不满的、要求每个各一份的算未达成；缓存和备用存储位置少了它。在放置策略页去掉或换掉它。`, action: { label: '去修改', page: 'policy' } })
  }
  return out
}

/** 加密的存储位置打不开：这台机器上没有主密钥，或者存它的文件读不出来。概览页列出，导航上计在加密页。 */
export function encryptionAttention(status: Status): AttentionItem[] {
  if (status.masterKeyProblem != null) {
    return [{ level: 'bad', title: '这台机器上存主密钥的文件读不出来', detail: `加密的存储位置打不开：${status.masterKeyProblem}`, action: { label: '查看', page: 'encryption' } }]
  }
  const id = status.masterKeyMissing
  return id == null ? [] : [{ level: 'bad', title: '这台机器上没有主密钥', detail: `加密的存储位置打不开。导入编号 ${id} 的主密钥的备份就能用，数据没有坏。`, action: { label: '导入', page: 'encryption' } }]
}

/**
 * 完整性方面需要用户处理的事，概览页列出，导航上计数：上次检查发现没有好副本的 object，
 * 暂停了自动修复的存储位置（照常修复或者重新检查之后消失），上次检查发现、但没有隔离的其他有问题的副本
 * （重新检查通过后消失），现在被隔离、等待确认删除的副本（删除后消失）。
 */
export function checkAttention(status: Status): AttentionItem[] {
  const c = status.lastCheck
  const out: AttentionItem[] = []
  const action = { label: '查看', page: 'tasks' as const }
  if (c && c.lostObjectCount > 0) {
    out.push({ level: 'bad', title: `上次检查发现 ${c.lostObjectCount.toLocaleString()} 个 object 没有好副本`, detail: '它们的副本都损坏或丢失，这部分数据读不出来，要从备份找回。', action })
  }
  const broken = status.undecodableObjectCount
  if (broken > 0) {
    out.push({ level: 'bad', title: `${broken.toLocaleString()} 个 object 的副本完好，但解不开`, detail: '读到它们的文件会失败。每份副本都一样，不是存储位置的问题。先在设置页检查元数据库；哪些文件、什么原因写在后台事件里。', action })
  }
  const h = status.recoveryHold
  if (h) {
    const from = h.origin === 'snapshot' ? '快照' : '备份'
    out.push(
      h.checkedAt == null
        ? { level: 'warn', title: `元数据库是从${from}恢复的，恢复之后的检查还没有做完`, detail: '做完之前不删除任何 object 文件、不移除任何副本（恢复保护）。常驻进程会自己做这次检查，把所有的存储位置都接上。', action }
        : { level: 'warn', title: `恢复保护还在：${h.missing.join('、')} 没有查全`, detail: `元数据库是从${from}恢复的，那之后可能有副本搬到了没查全的存储位置上，所以仍然不删除任何 object 文件、不移除任何副本。接上它们会再检查一次；确定不等它们了，在任务页解除。`, action },
    )
  }
  for (const p of status.repairPaused) {
    out.push({ level: 'warn', title: `${p.location} 一次丢失了大量副本，已暂停对它的自动修复`, detail: `它上面 ${(p.missing + p.corrupt).toLocaleString()} 份有问题的副本没有隔离，也不会从别处补。多半是路径、挂载或账号出了问题：修好后重新检查；确认真的丢了，在任务页照常修复。`, action })
  }
  if (c && c.lostObjectCount === 0) {
    // 暂缓修复的那些上面已经单独列出。
    const held = status.repairPaused.reduce((n, p) => n + p.missing + p.corrupt, 0)
    const unhandled = c.corrupt + c.missing - c.quarantinedCount - held
    if (unhandled > 0) out.push({ level: 'warn', title: `上次检查发现 ${unhandled.toLocaleString()} 份副本损坏或丢失`, detail: '它们的 object 另有好副本，数据还读得出；修复时没有隔离它们（修复前重新核对时情况变了，或者找不到当下通过的另一份），再检查一次。', action })
  }
  if (status.quarantinedCount > 0) {
    out.push({ level: 'warn', title: `${status.quarantinedCount.toLocaleString()} 份被隔离的副本等待确认删除`, detail: '检查时发现它们损坏或丢失，已经隔离：不再算数，调和器从好副本补一份。确认没用了在任务页删除；有的要删除后才能在原来的存储位置补一份。', action: { label: '去处理', page: 'tasks' } })
  }
  return out
}

/** 存储位置里需要用户处理的事，概览页列出，导航上计数。 */
export function locationAttention(locations: LocationInfo[], now: number): AttentionItem[] {
  const out: AttentionItem[] = []
  for (const l of locations) {
    if (l.desired === 'offline' || l.desired === 'pending') continue
    if (l.observed === 'offline') {
      const since = l.since ? ` ${span(now - l.since)}` : ''
      const what = l.onlyCopyBytes > 0 ? `其上有 ${size(l.onlyCopyBytes)} 的数据没有别处的副本，相关的文件现在读不了，名字和属性仍可浏览。` : l.objectCount > 0 ? '它上面的数据别处都有副本，读取不受影响。' : ''
      // 说清会不会自己回来、要用户做什么，按钮直接带到它的“上线”。
      const soon = l.reachable ? autoBackSoon(l) : null
      const reason = l.lastError ? `原因：${l.lastError}。` : ''
      const { failed, stuck } = l.autoBack ?? {}
      const how = stuck
        ? AUTO_BACK_STUCK_TEXT
        : failed && soon
        ? `原因：${failed}。${soon}再试；修好之后不想等就点“上线”。`
        : failed
        ? `上次自动恢复没有成功：${failed}。能访问之后，连着约 ${shortSpan(l.autoBack!.waitMs)}都能访问就再试。`
        : soon
        ? '不用做什么；不想等就点“上线”。'
        : l.reachable
        ? '又能访问了，点“上线”恢复使用。'
        : l.autoBack
        ? `接回来之后，连着约 ${shortSpan(l.autoBack.waitMs)}都能访问就自动恢复使用。${reason}`
        : l.notAttached === 'never-tried'
          ? '现在没有接入它，改期望状态不会接入它，要上线才能使用。'
          : `不会自动恢复，接回后要上线。${reason}`
      out.push({
        level: l.onlyCopyBytes > 0 ? 'bad' : 'warn',
        title: stuck ? `${l.name} 正在接入，还没有回应` : failed && soon ? `${l.name} 又能访问了，但自动恢复没有成功` : soon ? `${l.name} 又能访问了，${soon}自动恢复` : l.reachable ? `${l.name} 又能访问了，等你上线` : `${l.name} 离线${since}`,
        detail: how + what,
        action: { label: stuck ? '去查看' : '去上线', page: 'locations', locationId: l.id },
      })
    } else if (l.lastError && !l.lastErrorResolved) {
      out.push({ level: 'warn', title: `${l.name} 最近出过错`, detail: l.lastError, action: { label: '查看', page: 'locations', locationId: l.id } })
    }
    if (l.observed !== 'offline' && l.desired === 'enabled' && reserveHit(l)) {
      out.push({
        level: 'warn',
        title: `${l.name} 触到保留空间`,
        detail: `剩余 ${size(l.free)}，保留 ${size(l.reserve)}，暂时不再放入新数据；读和删除不受影响。这里有可淘汰的缓存副本时会淘汰它们，文件过了宽限期删掉、空间回升之后自动恢复；没有的话，要腾出空间，或者调低这个存储位置的保留空间（存储位置详情里“保留空间”旁的“设置”）。`,
        action: { label: '调整', page: 'locations', locationId: l.id },
      })
    }
  }
  return out
}
