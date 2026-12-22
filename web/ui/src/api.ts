/**
 * 接口调用的底层：发请求、把接口的小写加下划线字段转成小驼峰、记下和常驻进程的连接是否正常。
 * 各页面用的接口函数在 api/ 目录下，按页面分文件；它们把接口给的数据整理成 model/ 里的形状。
 */

/** 接口返回了错误（服务端有回应）。status 是 HTTP 状态码。 */
export class ApiError extends Error {
  status: number
  /** 接口在错误里另外给的字段（已转成小驼峰），例如上线被拒绝时读到的身份标记。 */
  detail: unknown
  constructor(status: number, message: string, detail?: unknown) {
    super(message)
    this.status = status
    this.detail = detail
  }
}

type ConnectionListener = (ok: boolean) => void
const listeners = new Set<ConnectionListener>()

/** 每个请求结束时通知一次：服务端有回应（不论成功失败）算连着，发不出去或收不到回应算断了。 */
export function onConnection(l: ConnectionListener): () => void {
  listeners.add(l)
  return () => {
    listeners.delete(l)
  }
}

export const reportConnection = (ok: boolean) => listeners.forEach((l) => l(ok))

/** 这些字段的值是用户写的键值表（存储位置标签），键不是字段名，不转换。 */
const OPAQUE = new Set(['tags'])

/** 把接口返回的小写加下划线字段名转成小驼峰，各层都转。 */
export function camel(v: unknown): unknown {
  if (Array.isArray(v)) return v.map(camel)
  if (v && typeof v === 'object') {
    return Object.fromEntries(
      Object.entries(v).map(([k, x]) => [k.replace(/_([a-z0-9])/g, (_, c: string) => c.toUpperCase()), OPAQUE.has(k) ? x : camel(x)]),
    )
  }
  return v
}

export type Query = Record<string, string | number | boolean | undefined>

/** 查询串；undefined 和 false 的不带，true 写成 1。 */
export function query(q: Query = {}): string {
  const p = new URLSearchParams()
  for (const [k, v] of Object.entries(q)) {
    if (v === undefined || v === false) continue
    p.set(k, v === true ? '1' : String(v))
  }
  const s = p.toString()
  return s ? '?' + s : ''
}

async function request<T>(path: string, init: RequestInit): Promise<T> {
  let r: Response
  try {
    r = await fetch(path, { ...init, headers: { 'X-Requested-With': 'filestore', ...(init.headers ?? {}) } })
  } catch (e) {
    // 自己中断的，不是断了。
    if (init.signal?.aborted) throw e
    reportConnection(false)
    throw new Error('连不上常驻进程')
  }
  reportConnection(true)
  const isJson = (r.headers.get('content-type') ?? '').includes('json')
  const body = isJson ? await r.json() : null
  if (!r.ok) throw new ApiError(r.status, body?.error ?? r.statusText, camel(body))
  return camel(body) as T
}

/** 读接口；signal 用来中断不再需要的请求。 */
export const get = <T = unknown>(path: string, q?: Query, signal?: AbortSignal) => request<T>(path + query(q), { signal })

/** 写接口：参数放在查询串里；body 传文件内容，或者整组一起保存的设置（表单编码，URLSearchParams）。 */
export const post = <T = unknown>(path: string, q?: Query, body?: BodyInit) => request<T>(path + query(q), { method: 'POST', body })

/** 错误 → 给用户看的一句话。 */
export const errorText = (e: unknown) => (e instanceof Error ? e.message : String(e))
