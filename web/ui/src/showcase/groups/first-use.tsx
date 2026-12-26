import { useState } from 'react'
import { type CreateForm, CreateView, type CreateViewProps } from '../../views/CreateView'
import type { Account } from '../../model/account'
import type { StoryGroup } from '../groups'

const me: Account = { uid: 1000, gid: 1000, user: 'user', group: 'user' }
const root: Account = { uid: 0, gid: 0, user: 'root', group: 'root' }

function CreateStory({ owner = '1000:1000', ownerCheck = me, ...rest }: Pick<CreateViewProps, 'busy' | 'error' | 'pathEditable' | 'ownerCheck' | 'windows'> & { owner?: string }) {
  const [form, setForm] = useState<CreateForm>({ name: '家庭库', dbPath: '/home/user/.local/share/filestore/fs.db', owner, tileSize: '64 MiB' })
  return <CreateView form={form} onForm={setForm} onCreate={() => {}} ownerCheck={ownerCheck} {...rest} />
}

export default {
  id: 'first-use',
  title: '首次使用',
  order: 10,
  stories: [
    { id: 'create', title: '创建文件系统', desc: '元数据库还不存在时只提供这一页。根目录的 uid:gid 先填好运行服务的用户。', el: <CreateStory />, bare: true },
    { id: 'create-error', title: '创建失败', desc: '服务端给的原因显示在按钮上方，表单留着，改了可以再试。', el: <CreateStory error="创建失败：/home/user/.local/share/filestore/fs.db 已经存在" />, bare: true },
    { id: 'create-root', title: '服务用 root 运行', desc: '先填好的是 root，提醒会有什么影响。', el: <CreateStory owner="0:0" ownerCheck={root} />, bare: true },
    { id: 'create-no-user', title: '没有这个用户', desc: '', el: <CreateStory owner="medai" ownerCheck={{ error: '这台机器上没有用户 medai' }} />, bare: true },
    { id: 'create-windows', title: 'Windows 上', desc: '没有 uid，可以不填。', el: <CreateStory owner="" ownerCheck={undefined} windows />, bare: true },
    { id: 'create-busy', title: '创建好了，等服务换成正常的界面', desc: '创建和等待期间表单不能改，按钮不能再点；服务换好后页面自己刷新。', el: <CreateStory busy="starting" />, bare: true },
    { id: 'create-fixed-path', title: '不能改元数据库路径', desc: '服务没有监听在本机地址时，路径只显示、不能改，说明怎么换。', el: <CreateStory pathEditable={false} />, bare: true },
  ],
} satisfies StoryGroup
