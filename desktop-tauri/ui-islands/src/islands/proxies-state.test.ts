import { describe, expect, it } from 'vitest'
import { enableHint, isMirrorOffItem, type ProxyPoolItem } from './proxies-state'

function item(overrides: Partial<ProxyPoolItem>): ProxyPoolItem {
  return {
    id: 'px_1',
    name: '节点',
    source: 'manual',
    enabled: true,
    protocol: 'http',
    host: '127.0.0.1',
    port: 7890,
    username: '',
    password: '',
    createdAt: 0,
    updatedAt: 0,
    lastTest: null,
    resolved: null,
    resolveError: null,
    ...overrides,
  } as ProxyPoolItem
}

/*
 * 2026-12-29：订阅节点的本页禁用曾被后端写成 `enabled: false`（来源侧镜像值），
 * 前端再把它当「来源侧关着」禁用开关 —— 禁一次就永远点不回来。
 * 这里锁住修复后的判定：订阅不再命中「来源侧关着」，只有 Clash 条目按来源侧判。
 */
describe('proxies-state 启用开关判定', () => {
  it('订阅节点 enabled:false（旧数据）不算来源侧关着，开关可点', () => {
    const sub = item({
      source: 'subscription', enabled: false, sourceEnabled: true,
      providerId: 'sub_1', node: 'H02',
    })
    expect(isMirrorOffItem(sub)).toBe(false)
    expect(enableHint(sub, 'Clash Verge')).toBe('已在本页禁用（打开开关即恢复）')
  })

  it('订阅节点 localDisabled 禁用同样不锁开关', () => {
    const sub = item({
      source: 'subscription', enabled: false, localDisabled: true, sourceEnabled: true,
      providerId: 'sub_1', node: 'H02',
    })
    expect(isMirrorOffItem(sub)).toBe(false)
    expect(enableHint(sub, 'Clash Verge')).toBe('已在本页禁用（打开开关即恢复）')
  })

  it('Clash 来源侧停用仍按来源侧判定并指路客户端', () => {
    const clash = item({
      source: 'clash', enabled: false, sourceEnabled: false, listenerUid: 'node-off',
    })
    expect(isMirrorOffItem(clash)).toBe(true)
    expect(enableHint(clash, 'Clash Verge')).toBe(
      '这条在 Clash Verge 里是停用的，本页启用不生效 —— 到 Clash Verge 里打开它',
    )
  })

  it('订阅节点开着时提示禁用会关掉本地监听端口', () => {
    const sub = item({
      source: 'subscription', enabled: true, sourceEnabled: true,
      providerId: 'sub_1', node: 'H02',
    })
    expect(enableHint(sub, 'Clash Verge')).toBe(
      '禁用后本端不再用它（引用它的账号回退直连），并会关掉它的本地监听端口',
    )
  })
})
