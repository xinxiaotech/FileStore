import type { ApplyDir, ApplyFile, ApplyGroup, ApplyImpact, ApplyRulesData, FileTagChange } from '../model/applyRules'
import { APPLY_GROUPS } from '../model/applyRules'

/** 绑定条件里用到的标签。 */
const BOUND: [string, string][] = [['类型', '封面'], ['重要度', '高'], ['类型', '原始录像'], ['用途', '录制'], ['用途', '导入']]

const GiB = 1024 ** 3

const ts: FileTagChange[] = [{ key: '类型', from: null, to: '原始录像' }, { key: '用途', from: null, to: '录制' }]

function files(n: number, prefix: string, ext: string, changes: FileTagChange[], on: boolean): ApplyFile[] {
  return Array.from({ length: n }, (_, i) => ({ name: `${prefix}-${String(i + 1).padStart(2, '0')}${ext}`, changes, on }))
}

function dir(path: string, fileCount: number, changes: FileTagChange[], on: boolean, listed?: ApplyFile[]): ApplyDir {
  return { path, fileCount, onCount: on ? fileCount : 0, changes, files: listed }
}

/** /录播 的规则改过（.ts、.flv 的“类型”从“录像”改成“原始录像”），又有一批从别处移进来的文件，还有两个在 /精选 下另有硬链接的。 */
const recordingGroups: ApplyGroup[] = [
  {
    id: 'add',
    dirs: [
      dir('2023', 412, ts, true),
      dir('直播回放', 188, [{ key: '重要度', from: null, to: '高' }], true),
      dir('2024', 12, [{ key: '类型', from: null, to: '原始录像' }], true, files(5, '2024-03 直播', '.flv', [{ key: '类型', from: null, to: '原始录像' }], true)),
    ],
  },
  { id: 'rewrite', dirs: [dir('2024', 640, [{ key: '类型', from: '录像', to: '原始录像' }], true)] },
  { id: 'remove', dirs: [dir('2024', 37, [{ key: '用途', from: '直播', to: null }], true)] },
  {
    id: 'overwrite',
    dirs: [
      dir('2023', 9, [{ key: '类型', from: '精选', to: '原始录像' }], false),
      dir('直播回放', 3, [{ key: '重要度', from: '低', to: '高' }], false),
    ],
  },
  // 这两个文件另有硬链接在 /精选 下，那里的规则给的“类型”是“精选”。
  { id: 'links', dirs: [dir('2024', 2, [{ key: '类型', from: '精选', to: '原始录像' }], false, files(2, '2024-05 直播', '.ts', [{ key: '类型', from: '精选', to: '原始录像' }], false))] },
]

export const applyRecordings: ApplyRulesData = {
  dir: '/录播',
  fileTotal: 6872,
  uploading: ['2024/2024-12 直播.ts'],
  computedAt: Date.UTC(2026, 11, 15, 9, 30),
  groups: recordingGroups,
  impact: impactOf(recordingGroups),
}

/** 规则和文件都没变过，没有要改的。 */
export const applyNothing: ApplyRulesData = {
  dir: '/照片',
  fileTotal: 16192,
  uploading: [],
  computedAt: Date.UTC(2026, 11, 15, 9, 30),
  groups: APPLY_GROUPS.map((g) => ({ id: g.id, dirs: [] })),
  impact: { files: 0, copyBytes: 0, moves: [] },
}

/**
 * 示意用：按选中的文件粗略估出放置影响。只有改到绑定条件里的标签（类型=封面、重要度=高、类型=原始录像、用途=录制、用途=导入）才换策略。
 * 重要度=高 命中第 2 条绑定（异地），要往网盘复制一份；类型=原始录像 命中第 3 条（不建读缓存）、用途=录制 命中第 4 条（写缓存，只影响以后的写入），都不用复制。
 * 同一个文件可能出现在几组里；这里各组的文件互不重叠，直接相加。
 */
export function impactOf(groups: ApplyGroup[]): ApplyImpact {
  const dirs = groups.flatMap((g) => g.dirs)
  const inCondition = (key: string, value: string | null) => BOUND.some(([k, v]) => k === key && v === value)
  const files = dirs.filter((d) => d.changes.some((c) => inCondition(c.key, c.from) || inCondition(c.key, c.to))).reduce((a, d) => a + d.onCount, 0)
  const toCloud = dirs.filter((d) => d.changes.some((c) => c.key === '重要度' && c.to === '高')).reduce((a, d) => a + d.onCount, 0)
  return { files, copyBytes: Math.round(toCloud * 0.35 * GiB), moves: toCloud ? ['外置盘 Seagate-4T → 网盘'] : [] }
}
