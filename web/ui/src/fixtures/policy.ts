import type { BindingDraft, BindingRow, DraftNote, FsLevelSettings, NewFileRules, PolicyPreview, ReplicaRequirement } from '../model/policy'

const GiB = 1024 ** 3

export const replicaRequirements: ReplicaRequirement[] = [
  {
    name: '保留',
    clauses: [{ n: 2, selector: 'media=hdd', spreadBy: 'disk', matched: ['外置盘 Seagate-4T', '外置盘 WD-8T', '旧盘 2T'] }],
    usedBy: 2,
  },
  {
    name: 'SSD 一份',
    clauses: [{ n: 1, selector: 'media=ssd', spreadBy: '', matched: ['内置 SSD'] }],
    usedBy: 2,
  },
  {
    name: '常在线',
    clauses: [
      { n: 1, selector: 'media=ssd', spreadBy: '', matched: ['内置 SSD'] },
      { n: 1, selector: 'media=hdd', spreadBy: '', matched: ['外置盘 Seagate-4T', '外置盘 WD-8T', '旧盘 2T'] },
    ],
    usedBy: 1,
  },
  {
    name: '只存一份',
    clauses: [{ n: 1, selector: 'media=hdd', spreadBy: '', matched: ['外置盘 Seagate-4T', '外置盘 WD-8T', '旧盘 2T'] }],
    usedBy: 1,
  },
  {
    name: '异地',
    clauses: [
      { n: 2, selector: 'media=hdd', spreadBy: 'disk', matched: ['外置盘 Seagate-4T', '外置盘 WD-8T', '旧盘 2T'] },
      { n: 1, selector: 'media=tape', spreadBy: '', matched: [] },
    ],
    usedBy: 0,
  },
]

export const bindings: BindingRow[] = [
  { id: '1', condition: [{ key: '类型', value: '封面' }], parts: { placement: '常在线', read: '不建缓存' }, fileCount: 1840, status: { kind: 'ok', text: '达成' } },
  { id: '2', condition: [{ key: '重要度', value: '高' }], parts: { placement: '保留', minCopies: '2 份，按 disk 计' }, fileCount: 20312, status: { kind: 'ok', text: '达成' } },
  { id: '3', condition: [{ key: '类型', value: '原始录像' }], parts: { placement: '只存一份' }, fileCount: 912, status: { kind: 'warn', text: '37 个未达成' } },
  { id: '4', condition: [{ key: '用途', value: '录制' }], parts: { write: '只写写缓存 SSD 一份' }, fileCount: 2752, status: { kind: 'ok', text: '达成' } },
  { id: '5', condition: [{ key: '用途', value: '导入' }], parts: { minCopies: '全部，按 disk 计' }, fileCount: 0, status: { kind: 'ok', text: '还没有文件' } },
]

export const fsLevel: FsLevelSettings = {
  parts: {
    placement: '保留',
    minCopies: '1 份',
    read: '读缓存 SSD 一份 · 7 天',
    write: '同时写全部',
    form: 'object 最大 64 MiB',
  },
  fromBuiltin: ['minCopies', 'write', 'form'],
  fileCount: 61204,
}

export const newFileRules: NewFileRules[] = [
  {
    dir: '/录播',
    rules: [
      { extensions: '.ts, .flv', labels: [{ key: '类型', value: '原始录像' }, { key: '用途', value: '录制' }], fileCount: 912 },
      { extensions: '.jpg, .png', labels: [{ key: '类型', value: '封面' }], fileCount: 1840 },
      { extensions: '', labels: [{ key: '重要度', value: '高' }], fileCount: 4120 },
    ],
  },
  { dir: '/照片', rules: [{ extensions: '', labels: [{ key: '重要度', value: '高' }], fileCount: 16192 }] },
  { dir: '/下载/整理中', orphanedAt: Date.UTC(2024, 10, 20), rules: [{ extensions: '.iso, .img', labels: [{ key: '类型', value: '镜像' }], fileCount: 37 }] },
]

/** 失效的规则很多：界面把它们折叠起来。 */
export const manyOrphans: NewFileRules[] = [
  ...newFileRules,
  ...['/下载/2023', '/下载/2022', '/临时/转码', '/临时/解压', '/旧相册'].map((dir, i) => ({
    dir,
    orphanedAt: Date.UTC(2024, 6 + i, 3),
    rules: [{ extensions: '', labels: [{ key: '用途', value: '临时' }], fileCount: 12 * (i + 1) }],
  })),
]

export const draftRecording: BindingDraft = {
  condition: [{ key: '类型', value: '原始录像' }],
  setPlacement: true,
  placement: '只存一份',
  setMinCopies: false,
  minCopies: 1,
  countBy: '',
  setRead: false,
  readCache: 'SSD 一份',
  readTtl: { value: 7, unit: 'day' },
  setWrite: false,
  concurrentCopies: 'all',
  writeCache: '',
  writeTtl: { value: 3, unit: 'day' },
  setForm: false,
  objectMax: { value: 64, unit: 'MiB' },
  compress: false,
  encrypt: false,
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
}

/** 保底份数多于预期位置能凑出的份数：保存时提示，照常可以保存。 */
export const draftConflict: BindingDraft = { ...draftRecording, setMinCopies: true, minCopies: 2, countBy: 'disk' }

/** 写回缓存：同时写 0 份持久副本，写缓存写成就回报，有持久性窗口。 */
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
  { kind: 'warn', text: '回报时还没有持久副本：写缓存“SSD 一份”独自就达到了保底份数（1 份），数据先只在内置 SSD 上，复制出持久副本之前这块盘坏了就会丢。要避免，把保底份数调到 2 份。' },
]

/** 没有写缓存却同时写 0 份持久副本：什么都没写，不能保存。 */
export const draftZeroNoCache: BindingDraft = { ...draftWriteCache, writeCache: '' }

export const zeroNoCacheNotes: DraftNote[] = [
  { kind: 'bad', text: '没有写缓存时，同时写的持久副本不能是 0 份：写入时什么都不会写。填 1 份以上，或者选一个写缓存。' },
]

export const preview: PolicyPreview = {
  fileCount: 912,
  bytes: 94 * GiB,
  from: '外置盘 WD-8T',
  to: '（不用复制，多出的一份会被回收）',
  space: { ok: true, text: '足够' },
}

export const previewConflict: PolicyPreview = {
  ...preview,
  conflict: '保底份数要 2 份（按 disk 计），而预期位置“只存一份”最多凑出 1 份。会按 1 份处理，不会让写入失败。',
}

export const previewNoSpace: PolicyPreview = {
  fileCount: 912,
  bytes: 94 * GiB,
  from: '外置盘 Seagate-4T',
  to: '网盘',
  space: { ok: false, text: '不足 · 网盘剩 12 GiB，还差 82 GiB' },
}
