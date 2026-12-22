import { cloud, oldDisk, seagate, ssd, wd8t } from './locations'
import { REQUIREMENT_DEFS, clauseMatches } from './requirements'
import type { PickableLocation } from '../views/LocationSelector'
import { laterText } from '../model/policy'
import type { BindingDraft, BindingRow, DraftNote, FsLevelSettings, NamedLocation, NewFileRules, PendingChange, PolicyPreview, ReplicaRequirement } from '../model/policy'

const GiB = 1024 ** 3

/** 由 requirements.ts 的定义和示意的存储位置算出“匹配到谁”；待启用的存储位置不算。 */
const inUse = [ssd, seagate, wd8t, cloud, oldDisk]
/** 选择器现在匹配到的存储位置；排空中的列出来但注明不算。 */
export function matchingLocations(selector: string, named?: NamedLocation[]): string[] {
  return inUse.filter((l) => clauseMatches({ selector, named }, l)).map((l) => (l.desired === 'drained' ? `${l.name}（排空中，不算）` : l.name))
}

/** 点名时可以勾选的存储位置，不是正常使用着的注明状态。 */
export const pickable: PickableLocation[] = inUse.map((l) => ({
  id: l.id,
  name: l.name,
  note: l.desired === 'drained' ? '排空' : l.observed === 'offline' ? '离线' : undefined,
}))

export const replicaRequirements: ReplicaRequirement[] = REQUIREMENT_DEFS.map((r) => ({
  name: r.name,
  usedBy: r.usedBy,
  clauses: r.clauses.map((c) => ({ ...c, matched: matchingLocations(c.selector, c.named) })),
}))

export const bindings: BindingRow[] = [
  { id: '1', condition: [{ key: '类型', value: '封面' }], parts: { placement: '常在线', read: '不建缓存' }, fileCount: 1840, placement: { state: 'met-unavailable', files: 902 } },
  { id: '2', condition: [{ key: '重要度', value: '高' }], parts: { placement: '异地', minCopies: '2 份，按 disk 计' }, fileCount: 20312, placement: { state: 'unmet', files: 664 } },
  { id: '3', condition: [{ key: '类型', value: '原始录像' }], parts: { read: '不建缓存' }, fileCount: 912, placement: null },
  { id: '4', condition: [{ key: '用途', value: '录制' }], parts: { write: '只写写缓存 SSD 一份' }, fileCount: 2752, placement: null },
  { id: '5', condition: [{ key: '用途', value: '导入' }], parts: { minCopies: '2 份，按 disk 计' }, fileCount: 0, placement: null },
]

export const fsLevel: FsLevelSettings = {
  parts: {
    placement: '保留',
    minCopies: '1 份',
    read: '读缓存 SSD 一份 · 7 天',
    write: '同时写全部',
    form: 'object 最大 8 MiB',
  },
  fromBuiltin: ['minCopies', 'write', 'form'],
  builtin: { placement: '1 份，任意存储位置', minCopies: '1 份', read: '不建缓存', write: '同时写全部', form: 'object 最大 8 MiB' },
  fileCount: 61204,
  // 默认不用备用存储位置。
  fallback: { selector: '', matched: [] },
  onFallback: null,
}

export const newFileRules: NewFileRules[] = [
  {
    id: '1',
    dir: '/录播',
    rules: [
      { extensions: '.ts, .flv', fileTags: [{ key: '类型', value: '原始录像' }, { key: '用途', value: '录制' }], fileCount: 912 },
      { extensions: '.jpg, .png', fileTags: [{ key: '类型', value: '封面' }], fileCount: 1840 },
      { extensions: '', fileTags: [{ key: '重要度', value: '高' }], fileCount: 3758 },
    ],
  },
  { id: '2', dir: '/照片', rules: [{ extensions: '', fileTags: [{ key: '重要度', value: '高' }], fileCount: 16192 }] },
  { id: '3', dir: '/下载/整理中', orphanedAt: Date.UTC(2026, 10, 20), rules: [{ extensions: '.iso, .img', fileTags: [{ key: '类型', value: '镜像' }], fileCount: 37 }] },
]

/** 失效的规则很多：界面把它们折叠起来。 */
export const manyOrphans: NewFileRules[] = [
  ...newFileRules,
  ...['/下载/2023', '/下载/2022', '/临时/转码', '/临时/解压', '/旧相册'].map((dir, i) => ({
    id: String(10 + i),
    dir,
    orphanedAt: Date.UTC(2026, 9, 3 + 7 * i),
    rules: [{ extensions: '', fileTags: [{ key: '用途', value: '临时' }], fileCount: 12 * (i + 1) }],
  })),
]

/** 编辑第 3 条（原始录像，原来只设了不建读缓存），加上预期位置“只存一份”。 */
export const draftRecording: BindingDraft = {
  condition: [{ key: '类型', value: '原始录像' }],
  setPlacement: true,
  placement: '只存一份',
  setMinCopies: false,
  minCopies: 1,
  countBy: '',
  setRead: true,
  readCache: '',
  readTtl: { value: 7, unit: 'day' },
  setWrite: false,
  concurrentCopies: 'all',
  writeCache: '',
  writeTtl: { value: 3, unit: 'day' },
  setForm: false,
  objectMax: { value: 8, unit: 'MiB' },
  fallback: '',
  compress: false,
  encrypt: false,
}

/** 每个各一份、点名的两个里有一个已经强制移除：条目算未达成，去掉它或换成别的。 */
export const requirementNamesRemoved: ReplicaRequirement = {
  name: '归档',
  usedBy: ['第 3 条 · 预期位置'],
  clauses: [{ n: 'all', selector: '', named: [{ id: cloud.id, name: cloud.name }, { id: '3d5a90c17be24f68a0c1d2e3f4051627', name: null }], spreadBy: '', matched: [cloud.name], canFill: false }],
}

/** 挑一份、点名的两个里有一个已经强制移除：剩下的够一份，照常达成，只提示去掉或换掉它。 */
export const requirementNamesRemovedMet: ReplicaRequirement = { ...requirementNamesRemoved, name: '归档一份', clauses: [{ ...requirementNamesRemoved.clauses[0], n: 1, canFill: true }] }

/** 也是挑一份，但剩下的那个正在排空：匹配得到，却放不进去，凑不满。 */
export const requirementNamesRemovedDraining: ReplicaRequirement = {
  ...requirementNamesRemoved,
  name: '旧盘一份',
  clauses: [{ ...requirementNamesRemoved.clauses[0], n: 1, named: [{ id: oldDisk.id, name: oldDisk.name }, requirementNamesRemoved.clauses[0].named![1]], matched: [oldDisk.name] }],
}

/** 编辑文件系统级设置：预期位置和读策略设置过，其余三部分用内置默认。没有文件标签条件。 */
export const draftFs: BindingDraft = {
  ...draftRecording,
  condition: [],
  setPlacement: true,
  placement: '保留',
  setRead: true,
  readCache: 'SSD 一份',
  readTtl: { value: 7, unit: 'day' },
  fallback: 'media=ssd',
}

/** 备用存储位置点名：选了网盘。 */
export const draftFsNamed: BindingDraft = { ...draftFs, fallback: '', fallbackNamed: [{ id: cloud.id, name: cloud.name }] }

/**
 * 现在的后端给得出的：绑定、副本要求、文件系统级设置都有，但没有存储形态、绑定的“预期位置是否达成”和新文件规则。
 * 备用存储位置是网盘，现在有一些副本临时放在那里。
 */
export const bindingsNow: BindingRow[] = bindings.map((r) => ({ id: r.id, condition: r.condition, parts: r.parts, fileCount: r.fileCount }))

export const fsLevelNow: FsLevelSettings = {
  parts: { placement: fsLevel.parts.placement, minCopies: fsLevel.parts.minCopies, read: fsLevel.parts.read, write: fsLevel.parts.write },
  fromBuiltin: ['minCopies', 'write'],
  builtin: { placement: '1 份，任意存储位置', minCopies: '1 份', read: '不建缓存', write: '同时写全部' },
  fileCount: fsLevel.fileCount,
  fallback: { selector: 'media=cloud', matched: ['网盘'] },
  onFallback: { objectCount: 312, bytes: 2.1 * 1024 ** 3 },
}

/** 第 3 条（原始录像，只设了读策略）上移到第 2 条（重要度=高，没设读策略）前面：两条设置的部分不重叠，换顺序不影响任何文件。 */
export const pendingMove: PendingChange = {
  title: '第 3 条上移',
  preview: { fileCount: 0, copyBytes: 0, moves: [], reclaimBytes: 0, reclaimFrom: [], space: null },
}

/** 删除第 2 条（重要度=高 → 异地）：这些文件改用文件系统级的“保留”，网盘上的一份会被回收。 */
export const pendingDelete: PendingChange = {
  title: '删除第 2 条绑定',
  preview: {
    fileCount: 20312,
    copyBytes: 0,
    moves: [],
    reclaimBytes: 3.4 * 1024 * GiB,
    reclaimFrom: ['网盘'],
    fewerCopies: '这 20,312 个文件的持久副本会从 3 份减到 2 份，多出的一份会被回收。',
    space: null,
  },
}

/** 给“异地”加上一份放在 SSD 上：用它的第 2 条绑定命中的文件都要往 SSD 复制一份，SSD 放不下。 */
export const requirementPreview: PolicyPreview = {
  fileCount: 20312,
  copyBytes: 3.4 * 1024 * GiB,
  moves: ['外置盘 Seagate-4T → 内置 SSD'],
  reclaimBytes: 0,
  reclaimFrom: [],
  space: { ok: false, text: '不足 · 内置 SSD 剩 410 GiB，还差约 3.0 TiB' },
}

/** 保底份数多于预期位置能凑出的份数：保存时提示，照常可以保存；凑不够的部分靠写缓存和备用存储位置，都没有时写入会失败。 */
export const draftConflict: BindingDraft = { ...draftRecording, setMinCopies: true, minCopies: 2, countBy: 'disk' }

/** 写回缓存：同时写 0 份持久副本，写缓存写成就算写好，有持久性窗口。 */
export const draftWriteCache: BindingDraft = {
  ...draftRecording,
  condition: [{ key: '用途', value: '录制' }],
  setPlacement: false,
  setWrite: true,
  concurrentCopies: 0,
  writeCache: 'SSD 一份',
}

/** draftWriteCache 按当前存储位置算出的提示。 */
export const writeCacheNotes: DraftNote[] = [
  { kind: 'warn', text: '写好时还没有持久副本：写缓存“SSD 一份”独自就达到了保底份数（1 份），数据先只在内置 SSD 上，复制出持久副本之前这块盘坏了就会丢。要避免，把保底份数调到 2 份。' },
  { kind: 'warn', text: '内置 SSD 现在触到保留空间，暂时不接收新数据：在它空出来之前，这些文件的写入不经过写缓存，直接写持久副本，会慢一些。' },
]

/** 没有写缓存却同时写 0 份持久副本：什么都没写，不能保存。 */
export const draftZeroNoCache: BindingDraft = { ...draftWriteCache, writeCache: '' }

export const zeroNoCacheNotes: DraftNote[] = [
  { kind: 'bad', text: '没有写缓存时，同时写的持久副本不能是 0 份：写入时什么都不会写。填 1 份以上，或者选一个写缓存。' },
]

/**
 * 原始录像从文件系统级的“保留”（两块盘各一份）改成“只存一份”：不用复制，多出一份。
 * 有一份在离线的 WD-8T 上：每份副本都读得到之前不删多余的，所以现在不回收，另外说以后会回收多少。
 */
export const preview: PolicyPreview = {
  fileCount: 912,
  copyBytes: 0,
  moves: [],
  reclaimBytes: 0,
  reclaimFrom: [],
  later: laterText({ bytes: 1.2 * 1024 * GiB, waiting: ['外置盘 WD-8T'], onHold: false }),
  space: null,
}

export const previewConflict: PolicyPreview = {
  ...preview,
  conflict: '保底份数要 2 份（按 disk 计），预期位置“只存一份”只放 1 份，多出的 1 份要靠写缓存或备用存储位置。现在没有设置备用存储位置：写缓存所在的内置 SSD 不接收新数据时，这些文件的写入会失败，不会悄悄只存 1 份。',
}

/** 把原始录像也放到“异地”：两块盘上已经各有一份（文件系统级的“保留”），还要往网盘复制一份，网盘放不下。 */
export const draftRecordingOffsite: BindingDraft = { ...draftRecording, placement: '异地' }

export const previewNoSpace: PolicyPreview = {
  fileCount: 912,
  copyBytes: 1.2 * 1024 * GiB,
  moves: ['外置盘 Seagate-4T → 网盘'],
  reclaimBytes: 0,
  reclaimFrom: [],
  space: { ok: false, text: '不足 · 网盘最后一次所见剩 804 GiB，还差约 430 GiB' },
}
