import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

const sse = vi.hoisted(() => ({
  receive: null as null | ((event: string, data: string) => void),
  connects: 0,
}))

vi.mock('../../../ui-shared/panel-events', () => ({
  PANEL_EVENTS_PATH: '/api/panel/events',
  readSseEvents: vi.fn(async (_response: unknown, signal: AbortSignal, receive: (event: string, data: string) => void) => {
    sse.connects += 1
    sse.receive = receive
    await new Promise<void>((_resolve, reject) => {
      if (signal.aborted) { reject(new Error('aborted')); return }
      signal.addEventListener('abort', () => reject(new Error('aborted')), { once: true })
    })
  }),
}))

import { subscribeScopedLiveRefresh } from '../../../ui-shared/page-live-refresh'

const flush = async () => { for (let i = 0; i < 6; i += 1) await Promise.resolve() }

describe('subscribeScopedLiveRefresh 切页恢复', () => {
  let page = 'requests'

  beforeEach(() => {
    vi.useFakeTimers()
    page = 'requests'
    sse.receive = null
    sse.connects = 0
  })

  afterEach(() => {
    vi.useRealTimers()
  })

  it('切走时清掉的节流刷新，在切回来后由 ready 补上', async () => {
    const onRefresh = vi.fn(async () => {})
    const open = vi.fn(async () => ({
      ok: true,
      headers: { get: (name: string) => name === 'content-type' ? 'text/event-stream' : null },
      body: null,
    })) as unknown as (path: string, signal: AbortSignal) => Promise<Response>

    const controller = subscribeScopedLiveRefresh({
      scope: 'requests',
      enabled: true,
      intervalMs: 1000,
      isActive: () => page === 'requests',
      open,
      onRefresh,
      windowEvents: ['wb:page'],
    })
    await flush()
    expect(sse.receive).not.toBeNull()
    expect(sse.connects).toBe(1)

    // 首次进页：挂载时已经拉过快照，ready 不应触发刷新。
    sse.receive!('ready', JSON.stringify({ requests: 1 }))
    await flush()
    expect(onRefresh).not.toHaveBeenCalled()

    // 离开前收到 change，刷新被节流排到 1 秒后，还没执行。
    sse.receive!('change', JSON.stringify({ requests: 2 }))
    await flush()
    expect(onRefresh).not.toHaveBeenCalled()

    // 切走：pause 清掉节流定时器，但 lastRevision 已经被推进到 2。
    page = 'overview'
    window.dispatchEvent(new CustomEvent('wb:page', { detail: 'overview' }))
    await flush()

    // 切回来：新连接的 ready 仍是 2。旧逻辑因 revision 相同会跳过，导致这批更新永久丢失。
    page = 'requests'
    sse.receive = null
    window.dispatchEvent(new CustomEvent('wb:page', { detail: 'requests' }))
    await flush()
    expect(sse.connects).toBe(2)
    expect(sse.receive).not.toBeNull()
    sse.receive!('ready', JSON.stringify({ requests: 2 }))
    await vi.advanceTimersByTimeAsync(1000)
    await flush()

    expect(onRefresh).toHaveBeenCalledTimes(1)
    controller.stop()
  })
})
