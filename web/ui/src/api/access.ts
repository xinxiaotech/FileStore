import { post } from '../api'
import type { AccessInfo } from '../model/access'
import type { Status } from './status'

const isLocal = (host: string) => ['127.0.0.1', 'localhost', '[::1]'].includes(host)

/** 把状态整理成访问方式页要的样子。at：打开网页用的地址；canChange：这个请求能不能管理。 */
export function accessOf(s: Status, at: { origin: string; hostname: string }, canChange: boolean): AccessInfo {
  return {
    host: s.host || '运行服务的机器',
    webAddress: `${at.origin}/`,
    listen: s.listen || '—',
    listenLocal: s.listenLocal,
    viaProxy: s.listenLocal && !isLocal(at.hostname),
    auth: s.auth,
    anyHost: s.anyHost,
    canChange,
    webdav: { on: s.webdav, address: `${at.origin}/dav/`, byFlag: s.webdavByFlag, recorded: s.webdavRecorded },
  }
}

/** 打开或关闭 WebDAV，记在那台机器的本机配置里。notRecorded：关掉了，但没能记下来的原因。 */
export const switchWebdav = (on: boolean) => post<{ on: boolean; notRecorded: string | null }>('/api/webdav', { on })
