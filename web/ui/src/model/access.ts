/** 从哪里能连到这个服务：网页和 WebDAV 的地址、谁能连、有没有登录。 */
export interface AccessInfo {
  host: string
  /** 现在打开网页用的地址。 */
  webAddress: string
  /** 服务监听的地址。 */
  listen: string
  /** 只监听本机：别的机器连不上。 */
  listenLocal: boolean
  /** 网页是用别的地址打开的，而服务只接受本机的连接：中间有代理。 */
  viaProxy: boolean
  /** 有没有设置登录。 */
  auth: boolean
  /** byFlag：这次启动带了 `--webdav`。recorded：本机配置里记着打开，不带它启动也会打开。没有开时 address 是开了之后的地址。 */
  webdav: { on: boolean; address: string; byFlag: boolean; recorded: boolean }
}
