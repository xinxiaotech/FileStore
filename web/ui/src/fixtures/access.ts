import type { AccessInfo } from '../model/access'

/** 默认的样子：只有本机能连，没有登录，WebDAV 关着。 */
export const accessLocal: AccessInfo = {
  host: 'nas-home',
  webAddress: 'http://127.0.0.1:8080/',
  listen: '127.0.0.1:8080',
  listenLocal: true,
  viaProxy: false,
  auth: false,
  anyHost: false,
  canChange: true,
  webdav: { on: false, address: 'http://127.0.0.1:8080/dav/', byFlag: false, recorded: false },
}

export const accessLocalWebdav: AccessInfo = { ...accessLocal, webdav: { ...accessLocal.webdav, on: true, recorded: true } }

/** 能从网络上连，有登录，WebDAV 开着。 */
export const accessNetwork: AccessInfo = {
  ...accessLocal,
  webAddress: 'http://nas-home:8080/',
  listen: '0.0.0.0:8080',
  listenLocal: false,
  auth: true,
  webdav: { on: true, address: 'http://nas-home:8080/dav/', byFlag: false, recorded: true },
}

/** 在 HTTPS 代理后面。 */
export const accessProxy: AccessInfo = {
  ...accessLocal,
  webAddress: 'https://files.example/',
  viaProxy: true,
  auth: true,
  webdav: { on: true, address: 'https://files.example/dav/', byFlag: true, recorded: true },
}

/** 监听在网络上，没有登录。 */
export const accessExposed: AccessInfo = { ...accessNetwork, webAddress: 'http://127.0.0.1:8080/', auth: false, webdav: { on: true, address: 'http://127.0.0.1:8080/dav/', byFlag: true, recorded: false } }

/** 同上，还放开了用别的地址打开；页面从别的机器打开，不能开关。 */
export const accessExposedAnyHost: AccessInfo = { ...accessNetwork, auth: false, anyHost: true, canChange: false, webdav: { ...accessNetwork.webdav, on: false, recorded: false } }

/** 在代理后面，没有登录：代理放进来的谁都能用。 */
export const accessProxyExposed: AccessInfo = { ...accessProxy, auth: false, webdav: { ...accessProxy.webdav, byFlag: false } }

/** 只监听本机、没有登录，为代理放开了用别的地址打开；页面在本机打开。 */
export const accessLocalAnyHost: AccessInfo = { ...accessLocalWebdav, anyHost: true }
