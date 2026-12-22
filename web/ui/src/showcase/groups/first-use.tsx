import { useState } from 'react'
import { type CreateForm, CreateView, type CreateViewProps } from '../../views/CreateView'
import type { StoryGroup } from '../groups'

function CreateStory({ busy, error, pathEditable, owner = '' }: Pick<CreateViewProps, 'busy' | 'error' | 'pathEditable'> & { owner?: string }) {
  const [form, setForm] = useState<CreateForm>({ name: '家庭库', dbPath: '/home/user/.local/share/filestore/fs.db', owner, tileSize: '64 MiB' })
  return <CreateView form={form} onForm={setForm} onCreate={() => {}} busy={busy} error={error} pathEditable={pathEditable} />
}

export default {
  id: 'first-use',
  title: '首次使用',
  order: 10,
  stories: [
    { id: 'create', title: '创建文件系统', desc: '元数据库还不存在时只提供这一页。所有者留空就是运行服务的用户。', el: <CreateStory />, bare: true },
    { id: 'create-error', title: '创建失败', desc: '服务端给的原因显示在按钮上方，表单留着，改了可以再试。', el: <CreateStory owner="user" error="创建失败：所有者要写成 UID 或 UID:GID，都是数字" />, bare: true },
    { id: 'create-busy', title: '创建好了，等服务换成正常的界面', desc: '创建和等待期间表单不能改，按钮不能再点；服务换好后页面自己刷新。', el: <CreateStory owner="1000:1000" busy="starting" />, bare: true },
    { id: 'create-fixed-path', title: '不能改元数据库路径', desc: '服务没有监听在本机地址时，路径只显示、不能改，说明怎么换。', el: <CreateStory pathEditable={false} />, bare: true },
  ],
} satisfies StoryGroup
