import { get, post } from '../api'

/** `/api/maintain` 能执行的任务。 */
export type MaintainTask = 'reconcile' | 'reclaim' | 'evict' | 'check' | 'repair'

/** 执行一个维护任务：做完才返回，结果是一句话。数据多时要很久。 */
export const maintain = async (task: MaintainTask) => (await post<{ message: string }>('/api/maintain', { task })).message

/** 常驻进程最近记下的后台事件（启动以来，最多留两百条），一条一句话，旧的在前。 */
export const getEvents = () => get<string[]>('/api/events')
