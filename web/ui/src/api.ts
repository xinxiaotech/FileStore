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

/**
 * 要改动什么的请求发出去了，没有收到回应：可能已经做了，也可能没有。不能说“没有做成”。
 */
export class NoAnswer extends Error {
  constructor() {
    super('没有收到回应，不知道做成了没有，先看看现在的情况再试')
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

/**
 * 读接口这么久没有读完就不等了，算读取失败。页面每隔几秒读一次、上一次没读完不发下一次，没有回应的请求
 * 不中断的话，之后就再也不读了；同一个服务能同时发的请求也只有几个。服务慢（副本很多时第一次数要十几秒）
 * 不会到这么久。
 */
const READ_LIMIT = 60_000

async function request<T>(path: string, init: RequestInit, limit?: AbortSignal, writes = false): Promise<T> {
  let r: Response
  let body
  try {
    r = await fetch(path, { ...init, signal: limit ?? init.signal, headers: { 'X-Requested-With': 'filestore', ...(init.headers ?? {}) } })
    const isJson = (r.headers.get('content-type') ?? '').includes('json')
    // 内容也要在时限内收完。
    body = isJson ? await r.json() : null
  } catch (e) {
    // 自己中断的，不是断了。
    if (init.signal?.aborted) throw e
    reportConnection(false)
    if (writes) throw new NoAnswer()
    throw new Error(limit?.aborted ? `常驻进程 ${READ_LIMIT / 1000} 秒没有回应` : '连不上常驻进程')
  }
  reportConnection(true)
  // 中间的代理没有等到服务的回应：做没做一样不知道。
  if (writes && (r.status === 502 || r.status === 504)) throw new NoAnswer()
  if (!r.ok) throw new ApiError(r.status, body?.error ?? r.statusText, camel(body))
  return camel(body) as T
}

/** 读接口，过了 READ_LIMIT 不等；给了 signal 的由调用方决定什么时候中断（例如要算很久的预览），没有时限。 */
export const get = <T = unknown>(path: string, q?: Query, signal?: AbortSignal) =>
  request<T>(path + query(q), { signal }, signal ? undefined : AbortSignal.timeout(READ_LIMIT))

/** 写接口：参数放在查询串里；body 传文件内容，或者整组一起保存的设置（表单编码，URLSearchParams）。 */
export const post = <T = unknown>(path: string, q?: Query, body?: BodyInit) => request<T>(path + query(q), { method: 'POST', body }, undefined, true)

/** 用 POST 发、但什么也不改的（预览之类）：没有收到回应就是没有算出来。 */
export const ask = <T = unknown>(path: string, q?: Query, body?: BodyInit) => request<T>(path + query(q), { method: 'POST', body })

/** 错误 → 给用户看的一句话。 */
export const errorText = (e: unknown) => (e instanceof Error ? e.message : String(e))

/** 一次改动没有做成时的话：failed 是写在原因前面的（“没有删除”）；没有收到回应时不能这样说，只说不知道。 */
export const failText = (failed: string, e: unknown) => (e instanceof NoAnswer ? e.message : `${failed}：${errorText(e)}`)
