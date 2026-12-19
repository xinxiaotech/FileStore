import type { BindingDraft, BindingRow, FsLevel, NamedPlacement, NewFileRules, PolicyPreview } from '../model/policy'

const GiB = 1024 ** 3

export const placements: NamedPlacement[] = [
  {
    name: '保留',
    requirements: [{ n: '2', selector: 'media=hdd', spread: 'disk', matched: ['外置盘 Seagate-4T', '外置盘 WD-8T', '旧盘 2T'] }],
    usedBy: 2,
  },
  {
    name: '常在线',
    requirements: [
      { n: '1', selector: 'media=ssd', spread: '', matched: ['内置 SSD'] },
      { n: '1', selector: 'media=hdd', spread: '', matched: ['外置盘 Seagate-4T', '外置盘 WD-8T', '旧盘 2T'] },
    ],
    usedBy: 1,
  },
  {
    name: '只存一份',
    requirements: [{ n: '1', selector: 'media=hdd', spread: '', matched: ['外置盘 Seagate-4T', '外置盘 WD-8T', '旧盘 2T'] }],
    usedBy: 1,
  },
  {
    name: '异地',
    requirements: [
      { n: '2', selector: 'media=hdd', spread: 'disk', matched: ['外置盘 Seagate-4T', '外置盘 WD-8T', '旧盘 2T'] },
      { n: '1', selector: 'media=tape', spread: '', matched: [] },
    ],
    usedBy: 0,
  },
]

export const bindings: BindingRow[] = [
  { id: '1', condition: '类型=封面', parts: { placement: '常在线', read: '不建缓存' }, files: 1840, status: { kind: 'ok', text: '达成' } },
  { id: '2', condition: '重要度=高', parts: { placement: '保留' }, files: 20312, status: { kind: 'ok', text: '达成' } },
  { id: '3', condition: '类型=原始录像', parts: { placement: '只存一份' }, files: 912, status: { kind: 'warn', text: '37 个未达成' } },
  { id: '4', condition: '用途=录制', parts: { write: '先写全部，至少写成 1 份' }, files: 2752, status: { kind: 'ok', text: '达成' } },
  { id: '5', condition: '用途=导入', parts: { write: '先写全部，至少写成全部' }, files: 0, status: { kind: 'ok', text: '还没有文件' } },
]

export const fsLevel: FsLevel = {
  parts: {
    placement: '保留',
    read: '读缓存 1 of media=ssd · 7 天',
    write: '先写全部，至少写成 1 份',
    form: 'object 最大 64 MiB',
  },
  fromBuiltin: ['write', 'form'],
  files: 61204,
}

export const newFileRules: NewFileRules[] = [
  {
    dir: '/录播',
    rules: [
      { extensions: '.ts, .flv', labels: ['类型=原始录像', '用途=录制'], files: 912 },
      { extensions: '.jpg, .png', labels: ['类型=封面'], files: 1840 },
      { extensions: '', labels: ['重要度=高'], files: 4120 },
    ],
  },
  { dir: '/照片', rules: [{ extensions: '', labels: ['重要度=高'], files: 16192 }] },
  { dir: '/下载/整理中', orphanedAt: Date.UTC(2024, 10, 20), rules: [{ extensions: '.iso, .img', labels: ['类型=镜像'], files: 37 }] },
]

/** 失效的规则很多：界面把它们折叠起来。 */
export const manyOrphans: NewFileRules[] = [
  ...newFileRules,
  ...['/下载/2023', '/下载/2022', '/临时/转码', '/临时/解压', '/旧相册'].map((dir, i) => ({
    dir,
    orphanedAt: Date.UTC(2024, 6 + i, 3),
    rules: [{ extensions: '', labels: ['用途=临时'], files: 12 * (i + 1) }],
  })),
]

export const draftRecording: BindingDraft = {
  condition: '类型=原始录像',
  setPlacement: true,
  placement: '只存一份',
  setRead: false,
  readCache: true,
  readCacheText: '1 of media=ssd，有效期 7 天，被读取时续期',
  setWrite: false,
  writeFirst: '全部',
  writeAtLeast: '1',
  writeCache: false,
  setForm: false,
  objectMax: '64 MiB',
  compress: false,
  encrypt: false,
}

/** 写策略要的份数多于预期位置的份数：保存时提示，照常可以保存。 */
export const draftConflict: BindingDraft = { ...draftRecording, setWrite: true, writeFirst: '全部', writeAtLeast: '2' }

export const preview: PolicyPreview = {
  files: 912,
  bytes: 94 * GiB,
  from: '外置盘 WD-8T',
  to: '（不用复制，多出的一份会被回收）',
  space: { ok: true, text: '足够' },
}

export const previewConflict: PolicyPreview = {
  ...preview,
  conflict: '写策略要求至少写成 2 份，而预期位置“只存一份”只有 1 份。会按“全部”（1 份）处理，不会让写入失败。',
}

export const previewNoSpace: PolicyPreview = {
  files: 912,
  bytes: 94 * GiB,
  from: '外置盘 Seagate-4T',
  to: '网盘',
  space: { ok: false, text: '不足 · 网盘剩 12 GiB，还差 82 GiB' },
}
