import { Card, Field, Note, Select } from './parts'

export interface CreateForm {
  name: string
  dbPath: string
  owner: string
  tileSize: string
}

/** 首次使用：元数据库还不存在时只提供这一页。 */
export function CreateView({ form, onForm, onCreate }: { form: CreateForm; onForm: (f: CreateForm) => void; onCreate: () => void }) {
  const set = (k: keyof CreateForm) => (v: string) => onForm({ ...form, [k]: v })
  return (
    <div className="fs" style={{ background: 'var(--bg)' }}>
      <div className="center">
        <div style={{ fontSize: 14, fontWeight: 700, color: 'var(--accent)', marginBottom: 10 }}>FileStore</div>
        <h1 style={{ fontSize: 30, marginBottom: 10 }}>创建你的文件系统</h1>
        <p className="lead" style={{ margin: '0 0 22px', fontSize: 14, maxWidth: 'none' }}>
          FileStore 把几块盘、分区或网盘合成一个目录树。目录结构和文件属性保存在<b>元数据库</b>里，数据保存在你之后添加的存储位置里。
        </p>
        <div className="stack">
          <Note kind="warn"><b>元数据库很重要。</b>没有它，存储位置里的数据无法还原成文件。它不在存储位置里，创建后请定期备份并放到别处。</Note>
          <Card>
            <div className="stack" style={{ gap: 16 }}>
              <Field label="文件系统名称" value={form.name} onChange={set('name')} hint="只用来显示，让你分清不同的文件系统；不影响数据。" />
              <Field label="元数据库路径" value={form.dbPath} mono onChange={set('dbPath')} hint="只在监听本机地址时可以改；要是绝对路径，文件不能已存在。" />
              <Field label="所有者" value={form.owner} onChange={set('owner')} hint="根目录的属主；从网页、WebDAV、命令行新建的文件都归它。默认是运行服务的用户；Windows 上取不到用户时，请在这里填写。" />
              <Select
                label="tile 大小"
                value={form.tileSize}
                onChange={set('tileSize')}
                options={[{ value: '64 MiB', label: '64 MiB（默认）' }, { value: '16 MiB', label: '16 MiB' }, { value: '256 MiB', label: '256 MiB' }]}
                hint={<>文件按这个大小切成一段段来管理，一段叫一个 tile。<b>创建后不能再改。</b>不确定就用默认值。</>}
              />
              <div><button type="button" className="btn primary" onClick={onCreate}>创建</button></div>
            </div>
          </Card>
          <span className="muted">创建完成后，同一个地址会换成正常的界面，并带你添加第一个存储位置。</span>
        </div>
      </div>
    </div>
  )
}
