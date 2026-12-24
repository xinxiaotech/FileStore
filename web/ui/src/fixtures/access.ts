import type { AccessInfo } from '../model/access'

/** 默认的样子：只有本机能连，没有登录，WebDAV 关着。 */
export const accessLocal: AccessInfo = {
  host: 'nas-home',
  webAddress: 'http://127.0.0.1:8080/',
  listen: '127.0.0.1:8080',
  listenLocal: true,
  viaProxy: false,
  auth: false,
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

/** 同上，页面经端口转发（比如容器的）打开：服务看到的不是本机来的连接，不能开关。 */
export const accessForwarded: AccessInfo = { ...accessExposed, canChange: false, webdav: { ...accessExposed.webdav, on: false, byFlag: false } }

/** 在代理后面，没有登录：代理放进来的谁都能用。 */
export const accessProxyExposed: AccessInfo = { ...accessProxy, auth: false, webdav: { ...accessProxy.webdav, byFlag: false } }
