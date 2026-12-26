import type { AccessInfo } from '../model/access'
import { Card, Chip, Kv, Note } from './parts'

/** 没有登录，前面又有代理：代理放进来的谁都能用。监听在网络上而没有登录的，别的机器连不上。 */
const exposed = (a: AccessInfo) => !a.auth && a.viaProxy

/** 没有保护时放在页面最上面的说明。 */
export function ExposedNote({ a }: { a: AccessInfo }) {
  if (!exposed(a)) return null
  return (
    <Note kind="bad">
      <b>没有登录，却能经代理连到。</b>
      这个页面是经代理打开的：代理放进来的任何人都能看、改、删全部文件，还能管理挂载、开关 WebDAV。
      请设置登录（环境变量 <span className="mono">FILESTORE_AUTH=用户名:密码</span>）再重新启动服务，或者确认代理自己要求登录。
    </Note>
  )
}

function whoText(a: AccessInfo) {
  if (a.auth && !a.listenLocal) return `能从网络上连到 ${a.host} 的设备`
  const direct = `直接连的只有 ${a.host} 这台机器`
  if (a.viaProxy) return `${direct}；你现在是经代理打开的，还有谁能连由代理决定`
  return a.listenLocal ? direct : `${direct}：没有设置登录，别的机器连过来会被拒绝`
}

const loginText = (a: AccessInfo) => (a.auth ? '要用户名和密码' : exposed(a) ? <Chip kind="bad">没有登录</Chip> : '不用登录')

/** 手机连不连得上，怎么连。 */
function phoneText(a: AccessInfo) {
  if (a.listenLocal && !a.viaProxy) return `现在连不上：直接连的只有 ${a.host}。`
  if (!a.listenLocal && !a.auth) return '现在连不上：没有登录时，别的机器连过来会被拒绝。先设置登录。'
  return '用支持 WebDAV 的文件管理应用，填上面的地址。'
}

/** 在那台机器上用本机的地址打开时，别的设备不能照抄这个地址。 */
function Elsewhere({ a }: { a: AccessInfo }) {
  const local = a.webAddress.match(/^https?:\/\/(127\.0\.0\.1|localhost|\[::1\])/)?.[1]
  if (!local || a.listenLocal || !a.auth) return null
  return <span className="muted">{`在别的设备上，把 ${local} 换成 ${a.host} 在网络上的地址。`}</span>
}

/** 别的设备连不上时，怎样让它们能连。 */
function OpenUp({ a }: { a: AccessInfo }) {
  if ((a.auth && !a.listenLocal) || a.viaProxy) return null
  return (
    <span className="muted">
      要让别的设备也能连：设置环境变量 <span className="mono">FILESTORE_AUTH=用户名:密码</span>{a.listenLocal ? <>，启动服务时加 <span className="mono">--listen 0.0.0.0:8080</span></> : '，再重新启动服务'}。
    </span>
  )
}

/** 网页的地址、谁能连、登录。 */
export function WebCard({ a }: { a: AccessInfo }) {
  return (
    <Card title="网页">
      <div className="stack" style={{ gap: 12 }}>
        <Kv
          label={64}
          rows={[
            ['地址', <span key="a"><span className="mono">{a.webAddress}</span> <Elsewhere a={a} /></span>],
            ['监听', <span className="mono" key="l">{a.listen}</span>],
            ['谁能连', whoText(a)],
            ['登录', loginText(a)],
          ]}
        />
        {a.auth && !a.listenLocal && a.webAddress.startsWith('http:') && <Note kind="warn">这个地址没有加密：密码和文件在网络上能被看到。网络不可信时，放在 HTTPS 代理后面。</Note>}
        <OpenUp a={a} />
      </div>
    </Card>
  )
}

/** WebDAV：开关、地址、谁能连、各系统怎么连。busy：正在开关；error：没有开成或没有记下来的原因。 */
export function WebdavCard({ a, busy, error, onSwitch }: { a: AccessInfo; busy?: boolean; error?: string; onSwitch: (on: boolean) => void }) {
  const on = a.webdav.on
  const secure = a.webdav.address.startsWith('https:')
  return (
    <Card
      title="WebDAV"
      right={
        <>
          <Chip kind={on ? 'ok' : 'mute'}>{on ? '已开启' : '未开启'}</Chip>
          <button type="button" className="btn small" aria-label={busy ? undefined : on ? '关闭 WebDAV' : '打开 WebDAV'} disabled={busy} onClick={() => onSwitch(!on)}>{busy ? (on ? '正在关闭…' : '正在打开…') : on ? '关闭' : '打开'}</button>
        </>
      }
    >
      <div className="stack" style={{ gap: 12 }}>
        <span>不装任何东西，用系统或手机应用自带的功能连上来，像网络驱动器一样读写全部文件。</span>
        {error && <Note kind="bad">{error}</Note>}
        <Kv
          label={64}
          rows={[
            ['地址', <span key="a"><span className="mono">{a.webdav.address}</span>{!on && <span className="muted">（打开后才能连）</span>} <Elsewhere a={a} /></span>],
            ['谁能连', whoText(a)],
            ['登录', a.auth ? '和网页用同一组用户名和密码' : loginText(a)],
          ]}
        />
        {on && (
          <Kv
            label={64}
            rows={[
              ['Windows', `文件资源管理器里“映射网络驱动器”，填上面的地址。${a.auth && !secure ? 'Windows 默认不肯通过没有加密的 HTTP 发密码，要用 HTTPS 地址。' : ''}`],
              ['macOS', '访达里“前往 → 连接服务器”，填上面的地址。'],
              ['手机', phoneText(a)],
            ]}
          />
        )}
        <span className="muted">
          {a.webdav.byFlag && !on
            ? '只在这次运行里关掉了：这次启动带了 --webdav，下次带着它启动又会打开。'
            : a.webdav.byFlag
              ? `由启动参数 --webdav 打开${a.webdav.recorded ? `；也记在 ${a.host} 上，不带 --webdav 启动也会打开` : '，不带它启动时不打开'}。`
              : `默认关闭。开关记在 ${a.host} 上，重启服务后不变。`}
        </span>
      </div>
    </Card>
  )
}
