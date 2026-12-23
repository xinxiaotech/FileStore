import { ask, get, post } from '../api'
import { size } from '../format'
import type { ApplyGroupId, ApplyImpact, ApplyRulesData } from '../model/applyRules'
import { laterText, type NewFileRules } from '../model/policy'
import type { Tag } from '../model/tag'
import type { Submitted } from './tasks'

/**
 * 新文件规则（`/api/rules`）和“对已有文件应用”（`/api/rules/apply/…`）。规则整组放在请求体里
 * （表单编码），每条是一对 extensions、tags；挑选写成 group=组:0|1、dir=组:0|1:子目录、file=组:0|1:inode 编号。
 */

interface ApiRule {
  id: number
  dir: string
  orphanedAt: number | null
  fileCount: number
  lines: { extensions: string; tags: Tag[]; fileCount: number }[]
}

export interface RuleInfo {
  rules: NewFileRules
  /** 带着这条规则打的标签的文件数（每个文件只算一次）。 */
  fileCount: number
}

const toRule = (r: ApiRule): RuleInfo => ({
  rules: {
    id: String(r.id),
    dir: r.dir,
    orphanedAt: r.orphanedAt ?? undefined,
    rules: r.lines.map((l) => ({ extensions: l.extensions, fileTags: l.tags, fileCount: l.fileCount })),
  },
  fileCount: r.fileCount,
})

/** 全部规则：设在目录上的在前，失效的在后。 */
export async function listRules(): Promise<RuleInfo[]> {
  const r = await get<{ rules: ApiRule[] }>('/api/rules')
  return r.rules.map(toRule)
}

/** 一个目录自己的规则（没有是 undefined），和它从哪个上级目录继承规则（没有是 undefined）。 */
export async function rulesOfDir(path: string): Promise<{ own?: RuleInfo; inheritedFrom?: string }> {
  const r = await get<{ rule: ApiRule | null; inheritedFrom: string | null }>('/api/rules/dir', { path })
  return { own: r.rule ? toRule(r.rule) : undefined, inheritedFrom: r.inheritedFrom ?? undefined }
}

/** 整组设置一个目录的规则。规则不能是空的，要去掉用 deleteRules。 */
export async function setRules(path: string, rules: { extensions: string; fileTags: Tag[] }[]): Promise<RuleInfo> {
  const body = new URLSearchParams()
  for (const r of rules) {
    body.append('extensions', r.extensions)
    body.append('tags', r.fileTags.map((t) => `${t.key}=${t.value}`).join(','))
  }
  return toRule(await post<ApiRule>('/api/rules/set', { path }, body))
}

/** 删除一条规则；返回带着它打的标签的文件数（标签保留）。 */
export async function deleteRules(id: string): Promise<number> {
  const r = await post<{ fileCount: number }>('/api/rules/delete', { id })
  return r.fileCount
}

/** 把失效的规则重新设到一个目录上。 */
export const attachRules = (id: string, path: string) => post<ApiRule>('/api/rules/attach', { id, path }).then(toRule)

interface ApiChange {
  key: string
  from: string | null
  to: string | null
}

interface ApiPreview {
  fileCount: number
  copyBytes: number
  routes: { from: string | null; to: string; bytes: number }[]
  reclaimBytes: number
  fewer: { fileCount: number; from: number; to: number } | null
  later: { bytes: number; waiting: string[]; onHold: boolean } | null
  short: { location: string; need: number; room: number | null }[]
  conflicts: string[]
}

interface ApiView {
  plan: number
  dir: string
  fileTotal: number
  uploading: string[]
  computedAt: number
  groups: {
    id: ApplyGroupId
    defaultOn: boolean
    dirs: { path: string; fileCount: number; onCount: number; changes: ApiChange[]; files: { ino: number; name: string; changes: ApiChange[]; on: boolean }[] }[]
  }[]
  impact: ApiPreview
}

/** 列出的改动：编号、视图用的数据，和逐个列出的文件的 inode 编号（按“组:子目录/名字”查）。 */
export interface ApplyPlanView {
  plan: number
  data: ApplyRulesData
  inodes: Map<string, number>
}

export const fileKey = (group: ApplyGroupId, path: string, name: string) => `${group}:${path}/${name}`

function toImpact(p: ApiPreview): ApplyImpact {
  const notes = [...p.conflicts]
  if (p.fewer) notes.unshift(`${p.fewer.fileCount.toLocaleString()} 个文件的持久副本会从 ${p.fewer.from} 份减到 ${p.fewer.to} 份${p.reclaimBytes > 0 ? '，多出的会被回收' : ''}。`)
  if (p.later) notes.push(laterText(p.later))
  for (const s of p.short) notes.push(`${s.location} 要放 ${size(s.need)}，${s.room == null ? '不知道还剩多少' : `只剩 ${size(s.room)}`}。`)
  return {
    files: p.fileCount,
    copyBytes: p.copyBytes,
    moves: p.routes.map((r) => `${r.from ?? '现在读不到的副本'} → ${r.to}（${size(r.bytes)}）`),
    notes: notes.length ? notes : undefined,
  }
}

function toView(v: ApiView): ApplyPlanView {
  const inodes = new Map<string, number>()
  const groups = v.groups.map((g) => ({
    id: g.id,
    dirs: g.dirs.map((d) => ({
      path: d.path,
      fileCount: d.fileCount,
      onCount: d.onCount,
      changes: d.changes,
      files: d.files.map((f) => {
        inodes.set(fileKey(g.id, d.path, f.name), f.ino)
        return { name: f.name, changes: f.changes, on: f.on }
      }),
    })),
  }))
  return { plan: v.plan, inodes, data: { dir: v.dir, fileTotal: v.fileTotal, uploading: v.uploading, computedAt: v.computedAt, groups, impact: toImpact(v.impact) } }
}

/** 挑选：按组、按子目录（组:子目录）、按文件（组:inode 编号），后者优先，没提到的按组的默认。 */
export interface ApplySelection {
  groups: Map<ApplyGroupId, boolean>
  dirs: Map<string, boolean>
  files: Map<string, boolean>
}

function selectionBody(s: ApplySelection): URLSearchParams {
  const body = new URLSearchParams()
  const bit = (on: boolean) => (on ? '1' : '0')
  for (const [g, on] of s.groups) body.append('group', `${g}:${bit(on)}`)
  for (const [k, on] of s.dirs) {
    const at = k.indexOf(':')
    body.append('dir', `${k.slice(0, at)}:${bit(on)}:${k.slice(at + 1)}`)
  }
  for (const [k, on] of s.files) {
    const at = k.indexOf(':')
    body.append('file', `${k.slice(0, at)}:${bit(on)}:${k.slice(at + 1)}`)
  }
  return body
}

/** 算出对这个目录应用规则会有哪些改动（按默认的挑选）。 */
export const planApply = (path: string) => ask<ApiView>('/api/rules/apply/plan', { path }).then(toView)

/** 按挑选重新给出各组的改动和对放置的影响。 */
export const viewApply = (plan: number, s: ApplySelection) => ask<ApiView>('/api/rules/apply/view', { plan }, selectionBody(s)).then(toView)

/** 按挑选作为后台任务执行。 */
export const startApply = (plan: number, s: ApplySelection) => post<Submitted>('/api/rules/apply/start', { plan }, selectionBody(s))
