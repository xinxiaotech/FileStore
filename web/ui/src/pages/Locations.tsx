import { useEffect, useState } from 'react'
import { api, post, size, type Location } from '../api'
import { ask } from '../components/dialog'
import { DirPicker } from '../components/DirPicker'
import { useLoad, type Notify } from '../common'

const DESIRED_LABEL = { enabled: '启用', 'read-only': '只读', offline: '离线', drained: '排空' } as const

export function Locations({ notify }: { notify: Notify }) {
  const { data, error, reload } = useLoad(() => api<Location[]>('/api/locations'), 5000)
  const setDesired = async (l: Location, desired: Location['desired']) => {
    const warn =
      desired === 'offline'
        ? `把 ${l.name} 设为离线：系统不会再读写它，数据只剩它一份的文件会读不到。继续？`
        : desired === 'drained'
          ? `排空 ${l.name}：系统会把它上面的数据按预期位置搬到别处，并不再往里写新数据。继续？`
          : null
    if (warn && !(await ask.confirm(warn, { danger: true }))) return
    try {
      await post('/api/location/desired', { name: l.name, desired })
      notify(`${l.name} 的期望状态已设为 ${DESIRED_LABEL[desired]}`)
    } catch (e) {
      notify((e as Error).message, true)
    }
    reload()
  }
  const remove = async (l: Location) => {
    const typed = await ask.prompt(
      `移除存储位置 ${l.name} 的记录（里面的文件不会被删除）。\n` +
        (l.only_copy_count > 0
          ? `注意：有 ${l.only_copy_count} 个 object 只有这里一份，移除后它们的数据读不到。\n`
          : '') +
        '请输入名称确认：',
      { match: l.name, danger: true },
    )
    if (typed === null) return
    const strict = l.desired === 'enabled' || l.desired === 'read-only' || l.replica_count > 0 || l.pending_delete_count > 0
    let force = false
    if (strict) {
      if (!(await ask.confirm(`${l.name} 还在使用中或还没排空。强制移除会丢掉这里的副本记录。确定？`, { danger: true }))) return
      force = true
    }
    try {
      const r = await post<{ lost: number }>('/api/location/remove', force ? { name: l.name, force: 1 } : { name: l.name })
      notify(r.lost > 0 ? `已移除 ${l.name}，${r.lost} 个 object 的数据现在读不到` : `已移除 ${l.name}`, r.lost > 0)
    } catch (e) {
      notify((e as Error).message, true)
    }
    reload()
  }
  const editTags = async (l: Location) => {
    const cur = Object.entries(l.tags)
      .map(([k, v]) => `${k}=${v}`)
      .join(',')
    const next = await ask.prompt('标签（键=值，逗号分隔；留空清除）', { value: cur })
    if (next === null) return
    try {
      await post('/api/location/tags', { name: l.name, tags: next })
      notify('标签已更新')
    } catch (e) {
      notify((e as Error).message, true)
    }
    reload()
  }
  if (error) return <p className="bad">{error}</p>
  if (!data) return null
  return (
    <>
      <p className="muted">
        期望状态是你的设置，状态是系统观察到的。排空会把这个存储位置上的数据按预期位置搬走；设为离线让系统不再使用它。
      </p>
      <table>
        <thead>
          <tr>
            {['名称', '驱动', '状态', '期望状态', '标签', '副本', '可用 / 总空间', '最近错误', '操作'].map((t) => (
              <th key={t}>{t}</th>
            ))}
          </tr>
        </thead>
        <tbody>
          {data.map((l) => (
            <tr key={l.name}>
              <td>{l.name}</td>
              <td>{l.driver}</td>
              <td>
                <span className={'badge ' + (l.attached && l.online ? 'good' : 'bad')}>
                  {!l.attached ? '没有接入' : l.online ? '在线' : '离线'}
                </span>
              </td>
              <td>
                <span className={'badge' + (l.desired === 'enabled' ? '' : ' warn')}>{DESIRED_LABEL[l.desired]}</span>
              </td>
              <td>
                {Object.entries(l.tags)
                  .map(([k, v]) => `${k}=${v}`)
                  .join(', ')}{' '}
                <a className="l" onClick={() => editTags(l)}>
                  编辑
                </a>
              </td>
              <td title="只有这一份的 object 数">
                {l.replica_count}
                {l.only_copy_count > 0 && <span className="warn"> （{l.only_copy_count} 个只有这一份）</span>}
                {l.desired === 'drained' && l.replica_count === 0 && l.pending_delete_count > 0 && (
                  <span className="muted"> 已搬空，{l.pending_delete_count} 个文件等待回收</span>
                )}
              </td>
              <td>
                {size(l.free)} / {size(l.total)}
                {l.total ? (
                  <div className="bar">
                    <i style={{ width: `${Math.max(0, Math.min(100, 100 - ((l.free ?? 0) / l.total) * 100))}%` }} />
                  </div>
                ) : null}
              </td>
              <td className="bad">{l.error ?? ''}</td>
              <td>
                {(Object.keys(DESIRED_LABEL) as Location['desired'][])
                  .filter((i) => i !== l.desired)
                  .map((i) => (
                    <button key={i} className={i === 'offline' || i === 'drained' ? 'danger' : ''} onClick={() => setDesired(l, i)}>
                      {DESIRED_LABEL[i]}
                    </button>
                  ))}
                <button className="danger" onClick={() => remove(l)}>移除</button>
              </td>
            </tr>
          ))}
        </tbody>
      </table>
      <AddLocation notify={notify} done={reload} />
      <PolicyPanel notify={notify} />
    </>
  )
}

/** 配置里只有一个目录路径的驱动：给路径输入框加浏览按钮，不必手写 键=值。 */
const PATH_DRIVERS = ['local-dir']

function AddLocation({ notify, done }: { notify: Notify; done: () => void }) {
  const drivers = useLoad(() => api<{ name: string; description: string }[]>('/api/drivers'))
  const [name, setName] = useState('')
  const [driver, setDriver] = useState('')
  const [config, setConfig] = useState('')
  const [path, setPath] = useState('')
  const [picking, setPicking] = useState(false)
  const chosen = driver || drivers.data?.[0]?.name || ''
  const byPath = PATH_DRIVERS.includes(chosen)
  const submit = async () => {
    try {
      await post('/api/location/add', { name, driver: chosen, config: byPath ? `path=${path}` : config })
      notify(`已添加并接入 ${name}`)
      setName('')
      setConfig('')
      setPath('')
      done()
    } catch (e) {
      notify((e as Error).message, true)
    }
  }
  const hint = drivers.data?.find((d) => d.name === chosen)?.description
  return (
    <>
      <h3>添加存储位置</h3>
      <div className="row">
        <input placeholder="名称" value={name} onChange={(e) => setName(e.target.value)} />
        <select value={chosen} onChange={(e) => setDriver(e.target.value)}>
          {drivers.data?.map((d) => (
            <option key={d.name} value={d.name} title={d.description}>{d.name}</option>
          ))}
        </select>
        {byPath ? (
          <>
            <input
              className="wide"
              placeholder="目录的绝对路径，文件内容存在这里"
              value={path}
              onChange={(e) => setPath(e.target.value)}
            />
            <button onClick={() => setPicking(true)}>浏览…</button>
          </>
        ) : (
          <textarea
            className="wide"
            placeholder={'配置，一行一个 键=值，例如\npath=/mnt/disk1'}
            value={config}
            onChange={(e) => setConfig(e.target.value)}
            rows={3}
          />
        )}
        <button className="primary" disabled={!name || !chosen || (byPath && !path)} onClick={submit}>添加</button>
      </div>
      {hint && <p className="muted">{hint}</p>}
      {picking && (
        <DirPicker
          title="选择存放文件内容的目录"
          start={path.startsWith('/') ? path : ''}
          onClose={() => setPicking(false)}
          onPick={(p) => {
            setPath(p)
            setPicking(false)
          }}
        />
      )}
    </>
  )
}

interface Policy {
  copies: number
  spread: string | null
  read_cache: string | null
  write_cache: string | null
  cache_ttl: number
  /** 数字，或 "all"。 */
  write_first: string
  write_at_least: string
}

/** 份数在表单里的写法：数字，或“全部”。 */
const countText = (v: string) => (v === 'all' ? '全部' : v)
const countParam = (v: string) => (v.trim() === '全部' || v.trim() === '' ? 'all' : v.trim())

function PolicyPanel({ notify }: { notify: Notify }) {
  const { data, reload } = useLoad(() => api<Policy>('/api/policy'))
  const [f, setF] = useState<{ copies: string; spread: string; first: string; atLeast: string; read: string; write: string; ttl: string }>()
  useEffect(() => {
    if (data)
      setF({
        copies: String(data.copies),
        spread: data.spread ?? '',
        first: countText(data.write_first),
        atLeast: countText(data.write_at_least),
        read: data.read_cache ?? '',
        write: data.write_cache ?? '',
        ttl: String(data.cache_ttl),
      })
  }, [data])
  if (!f) return null
  const set = (k: keyof typeof f) => (e: { target: { value: string } }) => setF({ ...f, [k]: e.target.value })
  const save = async () => {
    if (![f.first, f.atLeast].every((v) => /^(\d+|全部|)$/.test(v.trim()))) {
      notify('“先写几份”和“至少几份”要填正整数或“全部”', true)
      return
    }
    if (f.write && !(await ask.confirm('写缓存让写入先只有缓存副本，持久副本之后才补齐；在补齐之前数据没有持久保障。继续？', { danger: true }))) return
    try {
      await post('/api/policy', {
        copies: f.copies,
        spread: f.spread,
        write_first: countParam(f.first),
        write_at_least: countParam(f.atLeast),
        read_cache: f.read,
        write_cache: f.write,
        cache_ttl: f.ttl,
      })
      notify('策略已保存')
    } catch (e) {
      notify((e as Error).message, true)
    }
    reload()
  }
  return (
    <>
      <h3>放置策略</h3>
      <div className="form">
        <label>
          每个 object 存几份
          <input value={f.copies} onChange={set('copies')} />
          <small>2 份以上，一块盘坏了数据还在</small>
        </label>
        <label>
          分散标签
          <input value={f.spread} onChange={set('spread')} placeholder="例如 disk" />
          <small>副本尽量放在这个标签值不同的存储位置</small>
        </label>
        <label>
          写入时先写几份
          <input value={f.first} onChange={set('first')} placeholder="数字，或 全部" />
          <small>写入时同步写这么多份，其余在后台补齐</small>
        </label>
        <label>
          写成的少于几份时写入失败
          <input value={f.atLeast} onChange={set('atLeast')} placeholder="数字，或 全部" />
          <small>不能大于上一项；存储位置离线或写满时不会自动降低</small>
        </label>
        <label>
          读缓存放在哪些存储位置
          <input value={f.read} onChange={set('read')} placeholder="标签=值，留空不用" />
          <small>读过的数据在这里留一份缓存副本</small>
        </label>
        <label>
          写缓存放在哪些存储位置
          <input value={f.write} onChange={set('write')} placeholder="标签=值，留空不用" />
          <small>新写入先落在这里，之后再补齐持久副本；设了它，上面两项“先写几份”不起作用</small>
        </label>
        <label>
          缓存有效期（秒）
          <input value={f.ttl} onChange={set('ttl')} />
          <small>604800 秒是 7 天</small>
        </label>
        <div className="actions"><button className="primary" onClick={save}>保存策略</button></div>
      </div>
    </>
  )
}
