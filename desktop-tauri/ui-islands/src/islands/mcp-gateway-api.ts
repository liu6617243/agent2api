/**
 * MCP 网关 · 数据层（接口调用与类型）。
 *
 * 形状对齐后端 `core/mcp_gateway/mod.rs` 与 `api/mcp_gateway.rs`：
 *   · 后端 `downstream_view` / `overview` 用 camelCase；
 *   · `AggregatedTool` 也用 camelCase（externalName / toolName / inputSchema…）；
 *   · 管理接口全部走桌面壳 `api_request`（见 `plugins-shared` 的 `api`），
 *     与技能仓库 / 记忆中枢同一条通道，网页端由 protected 中间件鉴权。
 *
 * 密钥字段后端只回脱敏预览（valueHint + keep=true），输入框留空的语义是
 * 「沿用已保存的那份」，不回传明文。
 */

import { api } from './plugins-shared'
import { t } from '../i18n'

/* ─── 类型 ──────────────────────────────────────────────────── */

export type MgTransport = 'http' | 'sse' | 'stdio'
export type MgLifecycle = 'lazy' | 'eager' | 'disabled'

/** 后端 `SecretEntry` 的脱敏视图。 */
export type MgSecretView = {
  key: string
  valueHint: string
  /** 恒为 true，表示「沿用已保存的密文」。 */
  keep: boolean
}

/** 一条下游 MCP（`downstream_view`）。 */
export type MgDownstream = {
  id: string
  serverName: string
  name: string
  description: string
  transport: MgTransport
  url: string
  command: string
  args: string[]
  cwd: string
  timeoutSeconds: number
  enabled: boolean
  lifecycle: MgLifecycle
  /** 服务名被内置服务占着 → 目录里会忽略这条，工具走内置那一份。 */
  shadowedByBuiltin: boolean
  headers: MgSecretView[]
  env: MgSecretView[]
  createdAt: number
  updatedAt: number
}

/** 一条内置服务（装完就有，不是下游）。 */
export type MgBuiltinServer = {
  serverName: string
  id: string
}

/** 概览（`overview`）。 */
export type MgOverview = {
  enabled: boolean
  downstreamCount: number
  enabledCount: number
  byTransport: Record<string, number>
  discoveryLimit: number
  /** 路由路径（`/mcp/gateway`）。只用于展示「挂在哪个路径」，不能直接配进 AI 工具。 */
  endpoint: string
  /** 完整地址（`http://127.0.0.1:3065/mcp/gateway`），可直接粘进 AI 工具配置。 */
  endpointUrl: string
  /** 内置服务清单：不占下游配额、没有地址和密钥要填。 */
  builtinServers: MgBuiltinServer[]
}

/** 聚合工具目录里的一条（`AggregatedTool`）。 */
export type MgTool = {
  externalName: string
  toolName: string
  downstreamId: string
  serverName: string
  description: string
  definition: Record<string, unknown>
  /** 由内置服务提供（不经下游转发）。 */
  builtin: boolean
}

/** `GET /api/mcp-gateway/tools`。 */
export type MgToolsResult = { tools: MgTool[] }

/** `POST /api/mcp-gateway/refresh`。 */
export type MgRefreshResult = {
  ok: boolean
  downstreamCount: number
  reachedCount: number
  toolCount: number
  failures: Record<string, number>
  errors: Record<string, string>
  refreshedAt: number
}

/** `POST /api/mcp-gateway/call`。 */
export type MgCallResult = { ok: boolean; result?: unknown; error?: string }

/** 保存下游的输入：密钥条目留空表示沿用原值。 */
export type MgDownstreamInput = {
  serverName: string
  name: string
  description: string
  transport: MgTransport
  url: string
  /** 脱敏回显的条目：keep=true、value 留空 = 沿用。 */
  headers: Array<{ key: string; value?: string; keep?: boolean }>
  command: string
  args: string[]
  env: Array<{ key: string; value?: string; keep?: boolean }>
  cwd: string
  timeoutSeconds: number
  enabled: boolean
  lifecycle: MgLifecycle
}

/* ─── 接口 ──────────────────────────────────────────────────── */

export function getOverview(): Promise<MgOverview> {
  return api<MgOverview>('GET', '/api/mcp-gateway/overview')
}

export function getConfig(): Promise<{ enabled: boolean; discoveryLimit: number }> {
  return api('GET', '/api/mcp-gateway/config')
}

export function putConfig(body: { enabled?: boolean; discoveryLimit?: number }): Promise<{ ok: boolean }> {
  return api('PUT', '/api/mcp-gateway/config', body)
}

export function listDownstreams(): Promise<{ downstreams: MgDownstream[] }> {
  return api('GET', '/api/mcp-gateway/downstreams')
}

export function createDownstream(input: MgDownstreamInput): Promise<MgDownstream> {
  return api('POST', '/api/mcp-gateway/downstreams', input)
}

export function updateDownstream(id: string, input: MgDownstreamInput): Promise<MgDownstream> {
  return api('PUT', `/api/mcp-gateway/downstream/${encodeURIComponent(id)}`, input)
}

export function deleteDownstream(id: string): Promise<{ ok: boolean }> {
  return api('DELETE', `/api/mcp-gateway/downstream/${encodeURIComponent(id)}`)
}

export function toggleDownstream(id: string, enabled: boolean): Promise<{ ok: boolean; enabled: boolean }> {
  return api('POST', `/api/mcp-gateway/downstream/${encodeURIComponent(id)}/toggle`, { enabled })
}

export function refresh(): Promise<MgRefreshResult> {
  return api('POST', '/api/mcp-gateway/refresh')
}

export function listTools(): Promise<MgToolsResult> {
  return api('GET', '/api/mcp-gateway/tools')
}

export function callTool(name: string, arguments_: Record<string, unknown>): Promise<MgCallResult> {
  return api('POST', '/api/mcp-gateway/call', { name, arguments: arguments_ })
}

/** 从「MCP & Skills」页已登记的自定义 MCP 导入（只导结构，密钥需在网关页补填）。 */
export function importFromCustom(id: string): Promise<MgDownstream> {
  return api('POST', `/api/mcp-gateway/import?id=${encodeURIComponent(id)}`)
}

/**
 * 可导入的自定义 MCP 清单：复用工具服务的总览接口（custom=true 的 mcp 项），
 * 后端导入端点 `custom_mcp::find(id)` 认的正是这里的 id。
 */
export async function importableCustomMcps(): Promise<Array<{ id: string; name: string; description: string }>> {
  const rows = await api<Array<{
    id: string; protocol: string; custom?: boolean; name?: string; description?: string
  }>>('GET', '/api/tools/servers?protocol=mcp')
  return rows
    .filter(row => row.custom === true)
    .map(row => ({ id: row.id, name: row.name || row.id, description: row.description || '' }))
}

/** 本机 AI 工具里已经配好的 MCP（只读扫描，界面不显示密钥值）。 */
export interface MgDiscoverSource {
  id: string
  label: string
  path: string
  exists: boolean
  count: number
  error?: string
}

export interface MgDiscoveredServer {
  source: string
  sourceLabel: string
  path: string
  name: string
  serverName: string
  transport: MgTransport
  url: string
  command: string
  args: string[]
  envKeys: string[]
  headerKeys: string[]
  disabled: boolean
  imported: boolean
}

export interface MgDiscover {
  sources: MgDiscoverSource[]
  servers: MgDiscoveredServer[]
}

export function discoverMcps(): Promise<MgDiscover> {
  return api('GET', '/api/mcp-gateway/discover')
}

/** 从扫描结果导入：source 是来源 id，name 是原配置文件里的 server 名。 */
export function importDiscovered(source: string, name: string): Promise<MgDownstream> {
  return api('POST', '/api/mcp-gateway/import/discovered', { source, name })
}

/* ─── 展示辅助 ──────────────────────────────────────────────── */

export function transportLabel(value: MgTransport): string {
  switch (value) {
    case 'sse': return 'SSE'
    case 'stdio': return t('本地命令')
    default: return 'HTTP'
  }
}

/** 下游的连接目标：HTTP/SSE 显示地址，stdio 显示命令。 */
export function targetOf(item: MgDownstream): string {
  if (item.transport === 'stdio') return [item.command, ...item.args].join(' ').trim() || '—'
  return item.url || '—'
}

export function defaultInput(): MgDownstreamInput {
  return {
    serverName: '', name: '', description: '', transport: 'http',
    url: '', headers: [], command: '', args: [], env: [], cwd: '',
    timeoutSeconds: 60, enabled: true, lifecycle: 'lazy',
  }
}

/** 由已存在的下游生成编辑草稿：密钥条目回显成「沿用原值」。 */
export function inputFrom(item: MgDownstream): MgDownstreamInput {
  return {
    serverName: item.serverName,
    name: item.name,
    description: item.description,
    transport: item.transport,
    url: item.url,
    headers: item.headers.map(h => ({ key: h.key, value: '', keep: true })),
    command: item.command,
    args: [...item.args],
    env: item.env.map(e => ({ key: e.key, value: '', keep: true })),
    cwd: item.cwd,
    timeoutSeconds: item.timeoutSeconds,
    enabled: item.enabled,
    lifecycle: item.lifecycle,
  }
}

/**
 * 给 AI 工具复制的单入口配置（`mcpServers` 形状，WorkBuddy / Claude / Cursor 通用）。
 *
 * 三处刻意写死：
 *   · 键名是 `type` 不是 `transport` —— 各家读的都是 `type`（本仓 `discover.rs`
 *     也只认 `type` / 推断），写 `transport` 会被当成没写；
 *   · 必须带鉴权头 —— `/mcp/gateway` 走 `require_api_key`，不带 Key 一律 401，
 *     光有地址粘过去只会看到「Unauthorized」；
 *   · 必须带 `X-Agent` —— 网关内置的记忆中枢靠它决定记忆落
 *     `l1/<agent>/` 哪个目录、心跳记给谁。少了它工具照样能调，但所有客户端的
 *     记忆会混进同一个 `l1/mcp/`，接入页的「最近活跃」也永远是空的
 *     （老版本安装器就踩过这个坑，见 `memory/agents.rs` 里 `agentHeader` 的注释）。
 *     一键接入那条路是安装器自动写的，只有手抄这段才需要自己填。
 */
export function clientConfigSnippet(endpointUrl: string): string {
  return JSON.stringify({
    mcpServers: {
      'agent2api-gateway': {
        type: 'http',
        url: endpointUrl,
        headers: {
          Authorization: 'Bearer <你的 API Key>',
          'X-Agent': '<客户端 id，如 workbuddy / claude-code / codex>',
        },
      },
    },
  }, null, 2)
}
