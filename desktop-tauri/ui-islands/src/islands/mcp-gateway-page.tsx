import * as React from 'react'
import { createRoot } from 'react-dom/client'
import {
  Badge, Button, Dialog, DialogBody, DialogContent, DialogFooter, DialogHeader, DialogTitle,
  Field, FieldDescription, FieldLabel, Input, SegmentedControl, Select, SelectContent,
  SelectItem, SelectTrigger, SelectValue, Spinner, Switch, Textarea, confirmDialog,
} from '@ui'
import { mountOnPage } from '../island-lazy'
import { t } from '../i18n'
import * as g from './mcp-gateway-api'
import type { MgDownstream, MgDownstreamInput, MgLifecycle, MgSecretView, MgTool, MgTransport } from './mcp-gateway-api'
import { toast } from './mg-shared'

/**
 * Agent2API · MCP 网关（资源库下的一级页面）。
 *
 * 这个页面把用户登记的多个下游 MCP（stdio / HTTP / SSE）聚合成一个统一入口
 * `/mcp/gateway`。AI 工具只配这一个地址，通过四个网关工具按需发现并调用下游
 * 能力，不必为每个下游 MCP 各配一次，也不必一次性加载全部工具 schema。
 *
 * 页面分六块：概览 / 配置 / 下游列表 / 工具目录 / 试调用 / 从自定义 MCP 导入。
 * 所有接口见 `mcp-gateway-api.ts`，六个动作与后端 `api/mcp_gateway.rs` 一一对应。
 */

const PAGE_SELECTOR = '.page[data-page="mcp-gateway"]'

function errText(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

/* ─── 主组件 ─────────────────────────────────────────────────── */

function GatewayPage(): React.JSX.Element {
  const [overview, setOverview] = React.useState<g.MgOverview | null>(null)
  const [config, setConfig] = React.useState({ enabled: true, discoveryLimit: 50 })
  const [downstreams, setDownstreams] = React.useState<MgDownstream[]>([])
  const [tools, setTools] = React.useState<MgTool[]>([])
  const [loading, setLoading] = React.useState(true)
  const [busy, setBusy] = React.useState(false)

  // 内置服务名（装完就有，不是下游）。只在卡片头做说明用。
  const builtinNames = (overview?.builtinServers ?? []).map(server => server.serverName)

  // 弹窗与草稿
  const [editor, setEditor] = React.useState<{ id: string | null; draft: MgDownstreamInput } | null>(null)
  const [callTarget, setCallTarget] = React.useState<MgTool | null>(null)

  // silent：增删改后静默刷新数据，不把表格换成「加载中」占位。
  // 表格一卸载页面高度骤降，浏览器会把 scrollTop 夹到 0 —— 用户点时开关就跳回顶部。
  const loadAll = React.useCallback(async (silent = false) => {
    if (!silent) setLoading(true)
    try {
      const [o, c, d, tl] = await Promise.all([
        g.getOverview(), g.getConfig(), g.listDownstreams(), g.listTools(),
      ])
      setOverview(o)
      setConfig({ enabled: c.enabled, discoveryLimit: c.discoveryLimit })
      setDownstreams(d.downstreams)
      setTools(tl.tools)
    } catch (error) {
      toast(t('加载 MCP 网关失败：{error}', { error: errText(error) }), 'err')
    } finally {
      if (!silent) setLoading(false)
    }
  }, [])

  React.useEffect(() => { void loadAll() }, [loadAll])

  /* ── 配置 ─────────────────────────────────────────────────── */
  const saveConfig = async (patch: Partial<typeof config>) => {
    const next = { ...config, ...patch }
    setConfig(next)
    try {
      await g.putConfig(next)
      toast(t('配置已保存'), 'ok')
      const o = await g.getOverview()
      setOverview(o)
    } catch (error) {
      toast(t('保存失败：{error}', { error: errText(error) }), 'err')
    }
  }

  /* ── 下游增删改 ───────────────────────────────────────────── */
  const openCreate = () => setEditor({ id: null, draft: g.defaultInput() })
  const openEdit = (item: MgDownstream) => setEditor({ id: item.id, draft: g.inputFrom(item) })

  const saveDownstream = async () => {
    if (!editor) return
    setBusy(true)
    try {
      if (editor.id) await g.updateDownstream(editor.id, editor.draft)
      else await g.createDownstream(editor.draft)
      setEditor(null)
      toast(editor.id ? t('下游已更新') : t('下游已添加'), 'ok')
      await loadAll(true)
    } catch (error) {
      toast(t('保存失败：{error}', { error: errText(error) }), 'err')
    } finally {
      setBusy(false)
    }
  }

  const removeDownstream = async (item: MgDownstream) => {
    if (!await confirmDialog(t('确定删除「{name}」？该下游的工具会从目录中移除。', { name: item.name || item.serverName }), { destructive: true })) return
    try {
      await g.deleteDownstream(item.id)
      toast(t('已删除'), 'ok')
      await loadAll(true)
    } catch (error) {
      toast(t('删除失败：{error}', { error: errText(error) }), 'err')
    }
  }

  const toggle = async (item: MgDownstream) => {
    const next = !item.enabled
    // 乐观更新：开关立即变色，不等接口回来再跳一下。
    setDownstreams(prev => prev.map(d => d.id === item.id ? { ...d, enabled: next } : d))
    try {
      await g.toggleDownstream(item.id, next)
      await loadAll(true)
    } catch (error) {
      setDownstreams(prev => prev.map(d => d.id === item.id ? { ...d, enabled: item.enabled } : d))
      toast(t('操作失败：{error}', { error: errText(error) }), 'err')
    }
  }

  /* ── 目录刷新 ─────────────────────────────────────────────── */
  const doRefresh = async () => {
    setBusy(true)
    try {
      const result = await g.refresh()
      const tl = await g.listTools()
      setTools(tl.tools)
      toast(t('已刷新：{reached}/{total} 个下游可达，共 {count} 个工具', {
        reached: result.reachedCount, total: result.downstreamCount, count: result.toolCount,
      }), 'ok')
      const failed = Object.entries(result.errors || {})
      if (failed.length) {
        toast(t('{count} 个下游拉取失败：{detail}', {
          count: failed.length,
          detail: failed.map(([id, msg]) => `${id}: ${msg}`).join('; '),
        }), 'err')
      }
    } catch (error) {
      toast(t('刷新失败：{error}', { error: errText(error) }), 'err')
    } finally {
      setBusy(false)
    }
  }

  /* ── 导入（本机工具扫描 + agent2api 已登记） ──────────────── */
  const [importOpen, setImportOpen] = React.useState(false)
  const [customMcps, setCustomMcps] = React.useState<Array<{ id: string; name: string; description: string }>>([])
  const [discover, setDiscover] = React.useState<g.MgDiscover | null>(null)
  const [discoverLoading, setDiscoverLoading] = React.useState(false)
  const [importingKey, setImportingKey] = React.useState('')

  const loadImports = async () => {
    setDiscoverLoading(true)
    const [scanned, custom] = await Promise.allSettled([g.discoverMcps(), g.importableCustomMcps()])
    if (scanned.status === 'fulfilled') {
      setDiscover(scanned.value)
    } else {
      toast(t('扫描本机 MCP 配置失败：{error}', { error: errText(scanned.reason) }), 'err')
    }
    setCustomMcps(custom.status === 'fulfilled' ? custom.value : [])
    setDiscoverLoading(false)
  }

  const openImport = () => {
    setImportOpen(true)
    void loadImports()
  }

  const doImportSource = async (source: string, name: string) => {
    const key = `${source}::${name}`
    setImportingKey(key)
    try {
      const created = await g.importDiscovered(source, name)
      toast(t('已导入 {name}', { name: created.name || name }), 'ok')
      await loadImports()
      await loadAll(true)
    } catch (error) {
      toast(t('导入失败：{error}', { error: errText(error) }), 'err')
    } finally {
      setImportingKey('')
    }
  }

  const doImportCustom = async (id: string) => {
    if (!id) return
    setImportingKey(`custom::${id}`)
    try {
      await g.importFromCustom(id)
      toast(t('已导入，请在下游列表补填密钥后刷新目录'), 'ok')
      await loadImports()
      await loadAll(true)
    } catch (error) {
      toast(t('导入失败：{error}', { error: errText(error) }), 'err')
    } finally {
      setImportingKey('')
    }
  }

  /* ── 复制单入口配置 ───────────────────────────────────────── */
  /**
   * 完整地址：`overview.endpointUrl` 由后端按实际监听端口拼好。
   * 老版本只回 `/mcp/gateway` 这种半截路径，用户不知道该配哪个主机和端口，
   * 所以这里不再自己拼，缺失时也退到同形状的默认端口地址而不是裸路径。
   */
  const endpointUrl = overview?.endpointUrl || 'http://127.0.0.1:3065/mcp/gateway'

  const copyEndpoint = async () => {
    try {
      await navigator.clipboard.writeText(endpointUrl)
      toast(t('已复制入口地址'), 'ok')
    } catch {
      toast(t('复制失败，请手动复制'), 'err')
    }
  }

  const copySnippet = async () => {
    const snippet = g.clientConfigSnippet(endpointUrl)
    try {
      await navigator.clipboard.writeText(snippet)
      toast(t('已复制单入口配置，把 <你的 API Key> 和 X-Agent 换成实际值即可'), 'ok')
    } catch {
      toast(t('复制失败，请手动复制'), 'err')
    }
  }

  return (
    <div className='mg-wrap'>
      {/* 概览 */}
      <section className='mg-head'>
        <div>
          <h1>{t('MCP 网关')}</h1>
          <p className='mg-sub'>{t('把多个 MCP 聚合成一个入口。AI 工具只配这一个地址，按需发现并调用各下游能力。')}</p>
        </div>
        <div className='mg-head-actions'>
          <Button variant='outline' onClick={() => void loadAll()} disabled={loading}>{t('重新加载')}</Button>
          <Button variant='outline' onClick={() => void doRefresh()} disabled={busy}>
            {busy ? <Spinner className='h-4 w-4' /> : null}{t('刷新目录')}
          </Button>
        </div>
      </section>

      <section className='mg-stats'>
        <div className='mg-stat'><span className='mg-stat-k'>{t('网关状态')}</span>
          <span className='mg-stat-v'>{overview?.enabled ? t('已启用') : t('已停用')}</span></div>
        <div className='mg-stat'><span className='mg-stat-k'>{t('下游 MCP')}</span>
          <span className='mg-stat-v'>{overview?.downstreamCount ?? '—'} <small>{t('（启用 {n}）', { n: overview?.enabledCount ?? 0 })}</small></span></div>
        <div className='mg-stat'><span className='mg-stat-k'>{t('可用工具')}</span>
          <span className='mg-stat-v'>{tools.length}</span></div>
      </section>

      {/* 配置 */}
      <section className='mg-card'>
        <div className='mg-card-head'>
          <h2>{t('网关配置')}</h2>
          <p>{t('关闭后对外入口会直接返回「网关已停用」，不影响下游登记。')}</p>
        </div>
        <div className='mg-config-row'>
          <label className='mg-switch-row'>
            <Switch checked={config.enabled} onCheckedChange={(v: boolean) => void saveConfig({ enabled: v })} />
            <span>{t('启用 MCP 网关')}</span>
          </label>
          <Field className='mg-limit-field'>
            <FieldLabel htmlFor='mg-limit'>{t('发现默认返回条数')}</FieldLabel>
            <Input
              id='mg-limit' type='number' min={1} max={200}
              value={config.discoveryLimit}
              onChange={e => {
                const n = Number(e.target.value)
                if (Number.isFinite(n) && n >= 1 && n <= 200) setConfig(c => ({ ...c, discoveryLimit: n }))
              }}
              onBlur={() => void saveConfig({ discoveryLimit: config.discoveryLimit })}
            />
            <FieldDescription>{t('gateway_search_tools 未指定条数时的默认上限（1–200）。')}</FieldDescription>
          </Field>
        </div>
        {/* 接入地址：唯一一处给出完整地址的地方 —— 上面那张统计卡原来只显示
            `/mcp/gateway` 这种半截路径，用户不知道该配哪个主机和端口；而复制
            出来的配置里又写着 `<你的网关地址>`，等于让用户自己拼一个已知的值。 */}
        <div className='mg-endpoint-block'>
          <span className='mg-stat-k'>{t('统一入口')}</span>
          <div className='mg-endpoint-row'>
            <code className='mg-endpoint' title={endpointUrl}>{endpointUrl}</code>
            <Button variant='ghost' size='sm' onClick={() => void copyEndpoint()}>{t('复制地址')}</Button>
            <Button variant='outline' size='sm' onClick={() => void copySnippet()}>{t('复制单入口配置')}</Button>
          </div>
          <span className='mg-endpoint-hint'>{t('配到 AI 工具时要带 API Key（Authorization: Bearer）；Key 在「密钥」页创建，用一把启用的即可。')}</span>
          {/* 这条只对内置的记忆中枢生效：`X-Agent` 决定记忆落 `l1/<agent>/` 哪个
              目录、心跳记给谁。不填照样能调，只是各客户端的记忆会混在一起。 */}
          <span className='mg-endpoint-hint'>{t('再带上 X-Agent（填客户端 id，如 workbuddy / claude-code）：记忆靠它区分是哪个客户端写的。不填也能用，但所有客户端的记忆会混在一起。')}</span>
        </div>
      </section>

      {/* 下游列表 */}
      <section className='mg-card'>
        <div className='mg-card-head mg-card-head-row'>
          <div>
            <h2>{t('下游 MCP')}</h2>
            <p>{t('发现时不连接下游；调用时才连接。每次调用新建进程适合无状态下游，常驻复用适合有状态或高频的下游（空闲 10 分钟回收）。失败未达阈值前保留上次成功的目录。')}</p>
            {/* 内置服务不是下游：它不占配额、没有地址和密钥要填。写在卡片头，
                免得用户以为「少导入了什么」而去找它。 */}
            {builtinNames.length > 0 ? <p className='mg-builtin-hint'>
              {t('内置服务（装完就有，不用导入）：{names}', { names: builtinNames.join('、') })}
            </p> : null}
          </div>
          <div className='mg-inline-actions'>
            <Button variant='outline' onClick={() => void openImport()}>{t('导入已有的 MCP')}</Button>
            <Button onClick={openCreate}>{t('添加下游')}</Button>
          </div>
        </div>

        {loading ? <div className='mg-loading'><Spinner className='h-5 w-5' /> {t('加载中…')}</div>
          : downstreams.length === 0
            ? <div className='mg-empty'>{t('还没有下游 MCP。添加一个，或点「导入已有的 MCP」，把本机 WorkBuddy / Claude / Cursor 里已经配好的直接搬过来。')}</div>
            : <div className='mg-table-wrap'><table className='mg-table'>
              <thead><tr>
                <th>{t('显示名称')}</th><th>{t('类型')}</th>
                <th>{t('连接目标')}</th><th>{t('状态')}</th><th>{t('操作')}</th>
              </tr></thead>
              <tbody>
                {downstreams.map(item => <tr key={item.id}>
                  <td><div className='mg-name-cell'>
                    <span className='mg-name'>{item.name || item.serverName || '—'}</span>
                    {/* 服务名是对外工具名前缀，仍要可见。显示名与服务名不同时以小字附在下面，
                        一致时就不重复（大多数默认情况）。 */}
                    {item.name && item.name !== item.serverName
                      ? <span className='mg-server-sub'>{item.serverName}</span> : null}
                    {/* 这条被内置服务顶掉了：目录里用的是内置那份（不额外要 Key、
                        不多一跳）。只提示，删除仍由用户自己点。 */}
                    {item.shadowedByBuiltin ? <Badge variant='outline'>{t('已被内置取代')}</Badge> : null}
                  </div></td>
                  <td><Badge variant='secondary'>{g.transportLabel(item.transport)}</Badge></td>
                  <td className='mg-target' title={g.targetOf(item)}>{g.targetOf(item)}</td>
                  <td><label className='mg-switch-row'>
                    <Switch checked={item.enabled} onCheckedChange={() => void toggle(item)} />
                    <span>{item.enabled ? t('启用') : t('停用')}</span>
                  </label></td>
                  <td><div className='mg-row-actions'>
                    <Button variant='ghost' size='sm' onClick={() => openEdit(item)}>{t('编辑')}</Button>
                    <Button variant='ghost' size='sm' onClick={() => void removeDownstream(item)}>{t('删除')}</Button>
                  </div></td>
                </tr>)}
              </tbody>
            </table></div>}
      </section>

      {/* 工具目录 */}
      <section className='mg-card'>
        <div className='mg-card-head mg-card-head-row'>
          <div>
            <h2>{t('工具目录')}</h2>
            <p>{t('对外名 = 服务名 + 工具名。AI 工具用 search 找到对外名，再用 call 调用。')}</p>
          </div>
          <Badge variant='outline'>{t('{count} 个工具', { count: tools.length })}</Badge>
        </div>
        {tools.length === 0
          ? <div className='mg-empty'>{t('目录为空。添加下游后点「刷新目录」拉取工具。')}</div>
          : <div className='mg-table-wrap'><table className='mg-table'>
            <thead><tr><th>{t('对外名')}</th><th>{t('来自')}</th><th>{t('说明')}</th><th>{t('操作')}</th></tr></thead>
            <tbody>
              {tools.map(tool => <tr key={tool.externalName}>
                <td><code className='mg-tool-name'>{tool.externalName}</code></td>
                <td><div className='mg-name-cell'>
                  <span>{tool.serverName}</span>
                  {tool.builtin ? <Badge variant='outline'>{t('内置')}</Badge> : null}
                </div></td>
                <td className='mg-desc-cell'>{tool.description || '—'}</td>
                <td><Button variant='ghost' size='sm' onClick={() => setCallTarget(tool)}>{t('试调用')}</Button></td>
              </tr>)}
            </tbody>
          </table></div>}
      </section>

      {/* 编辑 / 新建下游弹窗 */}
      {editor ? <DownstreamEditor
        draft={editor.draft} id={editor.id} busy={busy}
        onChange={draft => setEditor(prev => prev ? { ...prev, draft } : prev)}
        onClose={() => setEditor(null)} onSave={() => void saveDownstream()}
      /> : null}

      {/* 导入弹窗 */}
      {importOpen ? <ImportDialog
        discover={discover} loading={discoverLoading} customMcps={customMcps}
        busyKey={importingKey}
        onRefresh={() => void loadImports()}
        onImportSource={(source, name) => void doImportSource(source, name)}
        onImportCustom={id => void doImportCustom(id)}
        onClose={() => setImportOpen(false)}
      /> : null}

      {/* 试调用弹窗 */}
      {callTarget ? <CallDialog
        tool={callTarget} onClose={() => setCallTarget(null)}
        onCall={(name, args) => g.callTool(name, args)}
      /> : null}
    </div>
  )
}

/* ─── 下游编辑器 ─────────────────────────────────────────────── */

function DownstreamEditor({ draft, id, busy, onChange, onClose, onSave }: {
  draft: MgDownstreamInput
  id: string | null
  busy: boolean
  onChange: (draft: MgDownstreamInput) => void
  onClose: () => void
  onSave: () => void
}): React.JSX.Element {
  const set = <K extends keyof MgDownstreamInput>(key: K, value: MgDownstreamInput[K]) =>
    onChange({ ...draft, [key]: value })

  const secretRows = (kind: 'headers' | 'env') => {
    const rows = draft[kind]
    const update = (index: number, patch: Partial<MgSecretView & { value: string }>) => {
      const next = rows.map((row, i) => i === index ? { ...row, ...patch } : row)
      set(kind, next as MgDownstreamInput[typeof kind])
    }
    return <div className='mg-kv'>
      {rows.map((row, i) => <div className='mg-kv-row' key={i}>
        <Input aria-label={t('名称')} placeholder={kind === 'headers' ? 'Authorization' : 'API_KEY'}
          value={row.key} onChange={e => update(i, { key: e.target.value })} />
        <Input aria-label={t('值')} type='password'
          placeholder={row.keep ? t('沿用已保存') : t('值')}
          value={(row as { value?: string }).value || ''}
          onChange={e => update(i, { value: e.target.value, keep: false })} />
        <Button variant='ghost' size='sm' onClick={() => set(kind, rows.filter((_, j) => j !== i) as MgDownstreamInput[typeof kind])}>{t('移除')}</Button>
      </div>)}
      <Button variant='outline' size='sm' onClick={() => set(kind, [...rows, { key: '', value: '', keep: false }] as MgDownstreamInput[typeof kind])}>
        {t('添加一行')}
      </Button>
    </div>
  }

  return (
    <Dialog open onOpenChange={next => { if (!next && !busy) onClose() }}>
      <DialogContent className='w-[min(720px,calc(100vw-48px))]' showCloseButton={!busy}>
        <DialogHeader><DialogTitle>{id ? t('编辑下游 MCP') : t('添加下游 MCP')}</DialogTitle></DialogHeader>
        <DialogBody>
          <div className='mg-form-grid'>
            <Field><FieldLabel htmlFor='mg-name'>{t('显示名称')}</FieldLabel>
              <Input id='mg-name' value={draft.name} onChange={e => set('name', e.target.value)} placeholder='GitHub' /></Field>
            <Field><FieldLabel htmlFor='mg-server'>{t('服务名')}</FieldLabel>
              <Input id='mg-server' value={draft.serverName} onChange={e => set('serverName', e.target.value)} placeholder='github' />
              <FieldDescription>{t('对外工具名前缀：服务名__工具名。只能用字母、数字、下划线和连字符。')}</FieldDescription></Field>
            <Field className='mg-form-full'><FieldLabel htmlFor='mg-desc'>{t('说明')}</FieldLabel>
              <Input id='mg-desc' value={draft.description} onChange={e => set('description', e.target.value)} /></Field>
            <Field><FieldLabel htmlFor='mg-transport'>{t('类型')}</FieldLabel>
              <Select value={draft.transport} onValueChange={v => set('transport', v as MgTransport)}>
                <SelectTrigger id='mg-transport'><SelectValue /></SelectTrigger>
                <SelectContent>
                  <SelectItem value='http'>HTTP</SelectItem>
                  <SelectItem value='sse'>SSE</SelectItem>
                  <SelectItem value='stdio'>{t('本地命令')}</SelectItem>
                </SelectContent>
              </Select></Field>
            <Field><FieldLabel htmlFor='mg-lifecycle'>{t('加载方式')}</FieldLabel>
              <Select value={draft.lifecycle} onValueChange={v => set('lifecycle', v as MgLifecycle)}>
                <SelectTrigger id='mg-lifecycle'><SelectValue /></SelectTrigger>
                <SelectContent>
                  <SelectItem value='lazy'>{t('每次调用新建进程')}</SelectItem>
                  <SelectItem value='eager'>{t('常驻复用进程')}</SelectItem>
                  <SelectItem value='disabled'>{t('停用')}</SelectItem>
                </SelectContent>
              </Select></Field>

            {draft.transport === 'stdio' ? <>
              <Field className='mg-form-full'><FieldLabel htmlFor='mg-command'>{t('命令')}</FieldLabel>
                <Input id='mg-command' value={draft.command} onChange={e => set('command', e.target.value)} placeholder='npx' /></Field>
              <Field className='mg-form-full'><FieldLabel htmlFor='mg-args'>{t('参数（每行一个）')}</FieldLabel>
                <Textarea id='mg-args' rows={3} value={draft.args.join('\n')}
                  onChange={e => set('args', e.target.value.split('\n').filter(Boolean))} /></Field>
              <Field className='mg-form-full'><FieldLabel htmlFor='mg-cwd'>{t('工作目录')}</FieldLabel>
                <Input id='mg-cwd' value={draft.cwd} onChange={e => set('cwd', e.target.value)} /></Field>
            </> : <Field className='mg-form-full'><FieldLabel htmlFor='mg-url'>{t('地址')}</FieldLabel>
              <Input id='mg-url' value={draft.url} onChange={e => set('url', e.target.value)} placeholder='https://mcp.example.com/mcp' />
              <FieldDescription>{t('只接受 http / https。')}</FieldDescription></Field>}

            <Field className='mg-form-full'><FieldLabel>{t('请求头')}</FieldLabel>{secretRows('headers')}</Field>
            <Field className='mg-form-full'><FieldLabel>{t('环境变量')}</FieldLabel>{secretRows('env')}</Field>
            <Field><FieldLabel htmlFor='mg-timeout'>{t('超时（秒）')}</FieldLabel>
              <Input id='mg-timeout' type='number' min={1} max={300} value={draft.timeoutSeconds}
                onChange={e => set('timeoutSeconds', Number(e.target.value) || 60)} /></Field>
            <label className='mg-switch-row mg-form-full'><Switch checked={draft.enabled} onCheckedChange={(v: boolean) => set('enabled', v)} />
              <span>{t('启用这个下游')}</span></label>
          </div>
        </DialogBody>
        <DialogFooter>
          <Button variant='outline' onClick={onClose} disabled={busy}>{t('取消')}</Button>
          <Button onClick={onSave} disabled={busy}>{busy ? <Spinner className='h-4 w-4' /> : null}{t('保存')}</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

/* ─── 导入弹窗 ───────────────────────────────────────────────── */

function ImportDialog({ discover, loading, customMcps, busyKey, onRefresh, onImportSource, onImportCustom, onClose }: {
  discover: g.MgDiscover | null
  loading: boolean
  customMcps: Array<{ id: string; name: string; description: string }>
  busyKey: string
  onRefresh: () => void
  onImportSource: (source: string, name: string) => void
  onImportCustom: (id: string) => void
  onClose: () => void
}): React.JSX.Element {
  const sources = discover?.sources ?? []
  const servers = discover?.servers ?? []
  return (
    <Dialog open onOpenChange={next => { if (!next) onClose() }}>
      <DialogContent className='w-[min(760px,calc(100vw-48px))]'>
        <DialogHeader><DialogTitle>{t('导入已有的 MCP')}</DialogTitle></DialogHeader>
        <DialogBody>
          <p className='mg-hint'>{t('从本机 AI 工具的配置文件里读取你已经配好的 MCP。只导入结构；env / headers 的值会从原文件读出并加密保存，界面上不显示。')}</p>

          <div className='mg-import-sources'>
            {sources.map(src => (
              <Badge
                key={src.id}
                variant={src.error ? 'destructive' : src.exists && src.count > 0 ? 'secondary' : 'outline'}
                shape='tag'
                className='mg-import-source'
              >
                {src.label}
                <span className='mg-import-source-count'>
                  {src.error ? t('读取失败') : src.exists ? String(src.count) : t('未找到')}
                </span>
              </Badge>
            ))}
          </div>

          <div className='mg-import-head'>
            <span className='mg-import-title'>{t('本机已配置的 MCP')}</span>
            <Button variant='ghost' size='sm' onClick={onRefresh} disabled={loading}>
              {loading ? <Spinner className='h-4 w-4' /> : null}{t('重新扫描')}
            </Button>
          </div>

          {loading && !discover
            ? <div className='mg-empty'>{t('正在扫描本机配置…')}</div>
            : servers.length === 0
              ? <div className='mg-empty'>{t('没有扫描到已配置的 MCP。确认上面这些路径是否存在，或看下方 agent2api 已登记项。')}</div>
              : <div className='mg-table-wrap'><table className='mg-table'>
                <thead><tr>
                  <th>{t('名称')}</th><th>{t('来源')}</th><th>{t('类型')}</th><th>{t('目标')}</th><th>{t('操作')}</th>
                </tr></thead>
                <tbody>{servers.map(item => {
                  const key = `${item.source}::${item.name}`
                  const raw = item.transport === 'stdio'
                    ? [item.command, ...item.args].filter(Boolean).join(' ')
                    : item.url
                  const target = raw.length > 64 ? `${raw.slice(0, 64)}…` : raw
                  return <tr key={key}>
                    <td>
                      <span className='mg-tool-name'>{item.name}</span>
                      {item.disabled ? <span className='mg-import-off'>{t('原配置已禁用')}</span> : null}
                    </td>
                    <td>{item.sourceLabel}</td>
                    <td>{g.transportLabel(item.transport)}</td>
                    <td className='mg-desc-cell'><code title={raw}>{target || '—'}</code></td>
                    <td>{item.imported
                      ? <span className='mg-import-done'>{t('已导入')}</span>
                      : <Button variant='ghost' size='sm' disabled={busyKey !== ''} onClick={() => onImportSource(item.source, item.name)}>
                        {busyKey === key ? <Spinner className='h-4 w-4' /> : null}{t('导入')}
                      </Button>}</td>
                  </tr>
                })}</tbody>
              </table></div>}

          {customMcps.length > 0 ? <>
            <div className='mg-import-head'>
              <span className='mg-import-title'>{t('agent2api 已登记的自定义 MCP')}</span>
            </div>
            <div className='mg-table-wrap'><table className='mg-table'>
              <thead><tr><th>{t('名称')}</th><th>{t('说明')}</th><th>{t('操作')}</th></tr></thead>
              <tbody>{customMcps.map(item => <tr key={item.id}>
                <td><span className='mg-tool-name'>{item.name || item.id}</span></td>
                <td className='mg-desc-cell'>{item.description || '—'}</td>
                <td><Button variant='ghost' size='sm' disabled={busyKey !== ''} onClick={() => onImportCustom(item.id)}>
                  {busyKey === `custom::${item.id}` ? <Spinner className='h-4 w-4' /> : null}{t('导入')}
                </Button></td>
              </tr>)}</tbody>
            </table></div>
          </> : null}
        </DialogBody>
        <DialogFooter>
          <Button variant='outline' onClick={onClose} disabled={busyKey !== ''}>{t('关闭')}</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

/* ─── 试调用弹窗 ─────────────────────────────────────────────── */

function CallDialog({ tool, onClose, onCall }: {
  tool: MgTool
  onClose: () => void
  onCall: (name: string, args: Record<string, unknown>) => Promise<g.MgCallResult>
}): React.JSX.Element {
  const [text, setText] = React.useState(() => {
    const schema = (tool.definition || {}) as { inputSchema?: { required?: string[]; properties?: Record<string, unknown> } }
    const shape: Record<string, unknown> = {}
    for (const key of schema.inputSchema?.required || []) shape[key] = ''
    return JSON.stringify(shape, null, 2)
  })
  const [busy, setBusy] = React.useState(false)
  const [result, setResult] = React.useState('')

  const run = async () => {
    setBusy(true); setResult('')
    try {
      const args = JSON.parse(text || '{}') as Record<string, unknown>
      const out = await onCall(tool.externalName, args)
      setResult(JSON.stringify(out, null, 2))
    } catch (error) {
      setResult(t('调用失败：{error}', { error: errText(error) }))
    } finally {
      setBusy(false)
    }
  }

  const schemaText = JSON.stringify((tool.definition as { inputSchema?: unknown })?.inputSchema ?? {}, null, 2)

  return (
    <Dialog open onOpenChange={next => { if (!next && !busy) onClose() }}>
      <DialogContent className='w-[min(720px,calc(100vw-48px))]' showCloseButton={!busy}>
        <DialogHeader><DialogTitle>{t('试调用')} · {tool.externalName}</DialogTitle></DialogHeader>
        <DialogBody>
          <div className='mg-call-grid'>
            <Field><FieldLabel>{t('参数（JSON）')}</FieldLabel>
              <Textarea rows={9} value={text} onChange={e => setText(e.target.value)} spellCheck={false} className='mg-code' /></Field>
            <Field><FieldLabel>{t('参数定义 inputSchema')}</FieldLabel>
              <Textarea rows={9} readOnly value={schemaText} className='mg-code' /></Field>
          </div>
          {result ? <Field><FieldLabel>{t('结果')}</FieldLabel>
            <pre className='mg-result'>{result}</pre></Field> : null}
        </DialogBody>
        <DialogFooter>
          <Button variant='outline' onClick={onClose} disabled={busy}>{t('关闭')}</Button>
          <Button onClick={() => void run()} disabled={busy}>{busy ? <Spinner className='h-4 w-4' /> : null}{t('调用')}</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

/* ─── 挂载 ───────────────────────────────────────────────────── */

let mounted = false

function mount(): void {
  if (mounted) return
  const section = document.querySelector<HTMLElement>(PAGE_SELECTOR)
  if (!section) return
  mounted = true
  section.replaceChildren()
  createRoot(section).render(<GatewayPage />)
}

mountOnPage('mcp-gateway', PAGE_SELECTOR, mount)
