import { ask, get, post } from '../api'

/**
 * 放置设置（`/api/policy`）：起了名字的副本要求、按文件标签的绑定、默认策略、备用存储位置。
 * 副本要求和绑定用编号互相引用；改动经 `/api/policy/change` 先预览、再保存，保存时带上读出时的版本号。
 */

/** 点名的一个存储位置；已经移除的没有名字。 */
export interface ApiNamed {
  id: string
  name: string | null
  removed: boolean
}

export interface ApiClause {
  /** 份数，或 all（符合条件的每个存储位置各一份）。 */
  count: number | 'all'
  /** 存储位置条件，写成 键=值,键=值；空表示任意存储位置。点名时是 null，看 named。 */
  selector: string | null
  /** 点名的存储位置；按标签时为 null。 */
  named: ApiNamed[] | null
  spreadBy: string | null
  /** 条件现在匹配到的存储位置的名字。 */
  matched: string[]
  /** 按现在的配置（存储位置都在线、有空间，排空中的不算）凑不凑得满要的份数。 */
  canFill: boolean
}

export interface ApiRequirement {
  id: number
  name: string
  clauses: ApiClause[]
  /** 被哪些地方引用，例如“第 2 条 · 持久副本要求”。 */
  usedBy: string[]
}

/** 策略的几个部分：没有给出的是 null。副本要求写编号。 */
export interface ApiParts {
  durableRequirement: number | null
  minCopies: { copies: number; countBy: string | null } | null
  read: { cache: number | null; ttl: number } | null
  write: { concurrentCopies: number | 'all'; cache: number | null; ttl: number } | null
}

export interface ApiBinding {
  id: number
  condition: { key: string; value: string }[]
  parts: ApiParts
  /** 命中的普通文件数：符合条件、而且前面的绑定没有先命中。 */
  fileCount: number
}

export interface ApiPolicy {
  /** 读出时的版本号，保存时带上；这期间设置被别处改过时保存被拒绝。 */
  version: string
  requirements: ApiRequirement[]
  bindings: ApiBinding[]
  defaultPolicy: ApiParts
  /** 一条绑定都没命中的普通文件数。 */
  /** 文件数是什么时候数的（毫秒）。 */
  filesCountedAt: number
  defaultPolicyFileCount: number
  /** 备用存储位置，写成 键=值,键=值，点名的在 fallbackNamed；两个都是 null 就是不用。它是整个文件系统的设置，不属于策略。 */
  fallback: string | null
  fallbackNamed: ApiNamed[] | null
  fallbackMatched: string[]
  /** 现在有副本放在备用存储位置上的 object 数和字节数。 */
  /** 下面两个数是什么时候数的（毫秒）；没数出来时为 null。 */
  fallbackCountedAt: number | null
  fallbackObjectCount: number
  fallbackBytes: number
  /** 按现在的存储位置，默认策略看得出的矛盾和需要知道的后果。 */
  warnings: { code: string; text: string }[]
}

export interface ApiPreview {
  /** 规划会变的普通文件数。 */
  fileCount: number
  /** 规划会变、但不属于任何文件的数据（例如等着回收的）。 */
  orphanBlobCount: number
  copyBytes: number
  /** 要复制的数据从哪里到哪里；from 为 null 时说不出从哪里读（例如现在没有可读的副本）。 */
  routes: { from: string | null; to: string; bytes: number }[]
  reclaimBytes: number
  reclaimFrom: { location: string; bytes: number }[]
  /** 持久副本会变少的文件数和变化前后的份数；不会变少时为 null。 */
  fewer: { files: number; from: number; to: number } | null
  /** 现在留着、以后才会回收的多余副本：在等哪些存储位置上线、是不是在等恢复后保护结束；没有时为 null。 */
  later: { bytes: number; waiting: string[]; onHold: boolean } | null
  /** 放不下的存储位置：要放的字节数和现在的余量（不知道时为 null）。 */
  short: { location: string; need: number; room: number | null }[]
  /** 保存后看得出的矛盾，例如保底份数多于持久副本要求能凑出的。 */
  conflicts: string[]
  /** 改的是副本要求时，改完的每个条目凑不凑得满（见 ApiClause.canFill），按顺序；别的改动为 null。 */
  canFill: boolean[] | null
}

/** 一次改动。副本要求和绑定的内容整组放在请求体里。 */
export type PolicyChange =
  | { op: 'create_requirement'; name: string; clauses: ApiClauseInput[] }
  | { op: 'update_requirement'; id: number; name: string; clauses: ApiClauseInput[] }
  | { op: 'delete_requirement'; id: number }
  | { op: 'set_default_policy'; parts: ApiParts; fallback: string; fallbackNamed: string[] }
  | { op: 'add_binding'; condition: string; parts: ApiParts }
  | { op: 'update_binding'; id: number; condition: string; parts: ApiParts }
  | { op: 'delete_binding'; id: number }
  | { op: 'reorder_bindings'; order: number[] }

export interface ApiClauseInput {
  count: number | 'all'
  /** 按标签的条件；点名时留空。 */
  selector: string
  /** 点名的存储位置的 id；按标签时是空的。 */
  named: string[]
  spreadBy: string
}

function partsBody(b: URLSearchParams, p: ApiParts) {
  if (p.durableRequirement != null) b.append('durable', String(p.durableRequirement))
  if (p.minCopies) {
    b.append('min_copies', String(p.minCopies.copies))
    b.append('count_by', p.minCopies.countBy ?? '')
  }
  if (p.read) {
    b.append('read', '1')
    b.append('read_cache', p.read.cache == null ? '' : String(p.read.cache))
    b.append('read_ttl', String(p.read.ttl))
  }
  if (p.write) {
    b.append('write', '1')
    b.append('concurrent_copies', String(p.write.concurrentCopies))
    b.append('write_cache', p.write.cache == null ? '' : String(p.write.cache))
    b.append('write_ttl', String(p.write.ttl))
  }
}

function request(c: PolicyChange): { q: Record<string, string | number>; body: URLSearchParams } {
  const body = new URLSearchParams()
  const q: Record<string, string | number> = { op: c.op }
  if ('id' in c) q.id = c.id
  switch (c.op) {
    case 'create_requirement':
    case 'update_requirement':
      body.append('name', c.name)
      for (const x of c.clauses) {
        body.append('count', String(x.count))
        body.append('selector', x.selector)
        body.append('named', x.named.join(','))
        body.append('spread_by', x.spreadBy)
      }
      break
    case 'set_default_policy':
      partsBody(body, c.parts)
      body.append('fallback', c.fallback)
      body.append('fallback_named', c.fallbackNamed.join(','))
      // 全部改回内置默认要明说，空的请求体不当成清空。
      if (!body.has('durable') && !body.has('min_copies') && !body.has('read') && !body.has('write') && !c.fallback.trim() && c.fallbackNamed.length === 0) body.append('clear', '1')
      break
    case 'add_binding':
    case 'update_binding':
      body.append('condition', c.condition)
      partsBody(body, c.parts)
      break
    case 'reorder_bindings':
      body.append('order', c.order.join(','))
      break
  }
  return { q, body }
}

export const getPolicy = () => get<ApiPolicy>('/api/policy')

/**
 * 没有命中绑定的文件要存几份持久副本：默认策略的持久副本要求里各个条目的份数加起来（每个条目各占不同的存储位置）。
 * 按配置凑不满的条目不算。没有设置持久副本要求时是内置默认的 1 份。
 */
export function defaultPolicyCopies(p: ApiPolicy): number {
  const id = p.defaultPolicy.durableRequirement
  if (id == null) return 1
  const clauses = p.requirements.find((r) => r.id === id)?.clauses ?? []
  // “全部”带分散条件时每个取值只有一份，接口没有给出有几个取值，至少一份。
  return clauses.filter((c) => c.canFill).reduce((n, c) => n + (c.count !== 'all' ? c.count : c.spreadBy ? Math.min(1, c.matched.length) : c.matched.length), 0)
}

/** 现有的普通文件数（各条绑定命中的，加上一条都没命中的）。 */
export const fileTotal = (p: ApiPolicy) => p.defaultPolicyFileCount + p.bindings.reduce((n, b) => n + b.fileCount, 0)

/** 改完会怎样：不保存；改动不合理时抛出原因。 */
export async function previewChange(c: PolicyChange): Promise<ApiPreview> {
  const { q, body } = request(c)
  return (await ask<{ preview: ApiPreview }>('/api/policy/change', { ...q, action: 'preview' }, body)).preview
}

/** 保存。version 是读出设置时的版本号；这期间被别处改过时被拒绝（409）。新建的副本要求和绑定的编号在 newId。 */
export function saveChange(c: PolicyChange, version: string) {
  const { q, body } = request(c)
  return post<{ preview: ApiPreview; newId: number | null; policy: ApiPolicy }>('/api/policy/change', { ...q, action: 'save', version }, body)
}
