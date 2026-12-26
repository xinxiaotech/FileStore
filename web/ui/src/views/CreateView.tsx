import type { AccountCheck } from '../model/account'
import { TILE_SIZES } from '../model/create'
import { Card, Field, Note, Select } from './parts'
import { RootOwnerField } from './RootOwnerField'

export interface CreateForm {
  name: string
  dbPath: string
  /** 根目录的 uid:gid，或者用户名。 */
  owner: string
  /** TILE_SIZES 里某一项的 label。 */
  tileSize: string
}

export interface CreateViewProps {
  form: CreateForm
  onForm: (f: CreateForm) => void
  onCreate: () => void
  /** 元数据库路径能不能在页面上改：只在服务监听本机地址时可以。默认可以。 */
  pathEditable?: boolean
  /** 填的用户是谁。 */
  ownerCheck?: AccountCheck
  /** 服务运行在 Windows 上，没有 uid。 */
  windows?: boolean
  /** creating：创建的请求发出去了；starting：创建好了，等服务换成正常的界面。这期间表单不能改。 */
  busy?: 'creating' | 'starting'
  /** 出了什么错（一句完整的话，例如“创建失败：”加服务端给的原因），显示在按钮上方。 */
  error?: string
}

/** 首次使用：元数据库还不存在时只提供这一页。 */
export function CreateView({ form, onForm, onCreate, pathEditable = true, ownerCheck, windows, busy, error }: CreateViewProps) {
  const set = busy ? undefined : (k: keyof CreateForm) => (v: string) => onForm({ ...form, [k]: v })
  return (
    <div className="fs" style={{ background: 'var(--bg)' }}>
      <div className="center">
        <div style={{ fontSize: 14, fontWeight: 700, color: 'var(--accent)', marginBottom: 10 }}>FileStore</div>
        <h1 style={{ fontSize: 30, marginBottom: 10 }}>创建你的文件系统</h1>
        <p className="lead" style={{ margin: '0 0 22px', fontSize: 14, maxWidth: 'none' }}>
          FileStore 把几块盘、分区或网盘合成一个目录树。目录结构和文件属性保存在<b>元数据库</b>里，数据保存在你之后添加的存储位置里。
        </p>
        <div className="stack">
          <Note kind="warn"><b>元数据库很重要。</b>没有它，存储位置里的数据无法还原成文件。它不在存储位置里；添加存储位置之后，服务会定期把它的快照放进去，丢了可以从那里恢复。如果这里原来有文件系统、是元数据库丢了，不要创建，用命令行 <span className="mono">filestore metadata snapshot restore</span> 恢复。</Note>
          <Card>
            <div className="stack" style={{ gap: 16 }}>
              <Field label="文件系统名称" value={form.name} onChange={set?.('name')} hint="只用来显示，让你分清不同的文件系统；不影响数据。可以不填，以后再起。" />
              {pathEditable ? (
                <Field label="元数据库路径" value={form.dbPath} mono onChange={set?.('dbPath')} hint="只在监听本机地址时可以改；要是绝对路径，文件不能已存在。" />
              ) : (
                <div className="field">
                  <span>元数据库路径</span>
                  <div className="mono" style={{ overflowWrap: 'anywhere' }}>{form.dbPath}</div>
                  <small className="hint">服务没有监听在本机地址，不能在页面上改。要换路径，用 <span className="mono">--db</span> 参数重新启动服务。</small>
                </div>
              )}
              <RootOwnerField value={form.owner} check={ownerCheck} onChange={set?.('owner')} windows={windows} />
              <Select
                label="tile 大小"
                value={form.tileSize}
                onChange={set?.('tileSize')}
                options={TILE_SIZES.map((t, i) => ({ value: t.label, label: i === 0 ? `${t.label}（默认）` : t.label }))}
                hint={<><b>创建后不能再改</b>，不确定就用默认值。tile 是管理文件内容的一格：文件按这个大小切成一格一格，记下每一格的内容存在哪些 object 里。</>}
              />
              {error && <div role="alert"><Note kind="bad">{error}</Note></div>}
              {busy === 'starting' && <div role="status"><Note kind="info">文件系统已经创建好，正在等服务换成正常的界面，马上就好。</Note></div>}
              <div><button type="button" className="btn primary" disabled={!!busy} onClick={onCreate}>{busy === 'creating' ? '正在创建…' : busy === 'starting' ? '正在启动…' : '创建'}</button></div>
            </div>
          </Card>
          <span className="muted">创建完成后，同一个地址会换成正常的界面，并带你添加第一个存储位置。</span>
        </div>
      </div>
    </div>
  )
}
