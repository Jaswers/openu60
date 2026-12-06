import { useEffect, useMemo, useState } from 'react'
import {
  Activity,
  AlertTriangle,
  BarChart3,
  CheckCircle2,
  Clock,
  Globe,
  ListChecks,
  Pause,
  Play,
  Plus,
  RefreshCw,
  Save,
  ShieldBan,
  ShieldCheck,
  X,
} from 'lucide-react'
import { api } from '../lib/api'
import { usePolledData } from '../lib/hooks'
import { fmtTime } from '../lib/format'
import {
  Badge,
  Button,
  Card,
  ErrorBox,
  Field,
  Input,
  KV,
  PageHeader,
  Spinner,
  Stat,
  Toggle,
  toast,
} from '../components/ui'

type HourPoint = {
  start: number
  queries: number
  blocked: number
}

type TopDomain = {
  domain: string
  count: number
}

type AdBlockStatus = {
  enabled: boolean
  active: boolean
  paused_until: number
  allow: string[]
  sources?: string[]
  list: {
    domains: number
    updated_at: number
    source: string
    updating: boolean
  }
  stats: {
    queries_24h: number
    blocked_24h: number
    block_rate: number
    devices_24h: number
    devices_now: number
    hourly: HourPoint[]
    top: TopDomain[]
  }
  last_error: string | null
}

const PAUSE_PRESETS = [
  { minutes: 5, label: '暂停 5 分钟' },
  { minutes: 15, label: '暂停 15 分钟' },
  { minutes: 60, label: '暂停 1 小时' },
  { minutes: 24 * 60, label: '暂停 24 小时' },
]

function fmtHour(ts: number): string {
  const d = new Date(ts * 1000)
  return `${String(d.getHours()).padStart(2, '0')}:00`
}

function fmtRemaining(untilSec: number): string {
  const diff = Math.max(0, untilSec - Math.floor(Date.now() / 1000))
  if (diff < 60) return `${diff} 秒后恢复`
  if (diff < 3600) return `${Math.ceil(diff / 60)} 分钟后恢复`
  const h = Math.floor(diff / 3600)
  const m = Math.ceil((diff % 3600) / 60)
  return m > 0 ? `${h} 小时 ${m} 分钟后恢复` : `${h} 小时后恢复`
}

export default function AdBlockPage() {
  const statusPoll = usePolledData<AdBlockStatus>(() => api.get('/api/adblock/status'), 5000)
  const data = statusPoll.data

  const [busy, setBusy] = useState('')
  const [allowInput, setAllowInput] = useState('')
  const [sourcesText, setSourcesText] = useState('')
  const [sourcesDirty, setSourcesDirty] = useState(false)

  useEffect(() => {
    if (data && !sourcesDirty) {
      setSourcesText((data.sources ?? []).join('\n'))
    }
  }, [data, sourcesDirty])

  const updateConfig = async (
    key: string,
    patch: Record<string, unknown>,
    successMsg: string,
  ) => {
    setBusy(key)
    try {
      const next = await api.put<AdBlockStatus>('/api/adblock/config', patch)
      statusPoll.setData(next)
      toast.success(successMsg)
    } catch (e: any) {
      toast.error(e.message)
    } finally {
      setBusy('')
    }
  }

  const toggleEnabled = (enabled: boolean) =>
    void updateConfig(
      'toggle',
      { enabled },
      enabled ? '广告拦截已开启（正在同步或加载规则）' : '广告拦截已关闭',
    )

  const pause = async (minutes: number, label: string) => {
    setBusy(`pause-${minutes}`)
    try {
      const next = await api.post<AdBlockStatus>('/api/adblock/pause', { minutes })
      statusPoll.setData(next)
      toast.success(`已${label}`)
    } catch (e: any) {
      toast.error(e.message)
    } finally {
      setBusy('')
    }
  }

  const resume = async () => {
    setBusy('resume')
    try {
      const next = await api.post<AdBlockStatus>('/api/adblock/resume')
      statusPoll.setData(next)
      toast.success('已立即恢复广告拦截')
    } catch (e: any) {
      toast.error(e.message)
    } finally {
      setBusy('')
    }
  }

  const triggerUpdate = async () => {
    setBusy('update')
    try {
      await api.post('/api/adblock/update')
      toast.info('已触发后台更新规则列表')
      await statusPoll.refresh()
    } catch (e: any) {
      toast.error(e.message)
    } finally {
      setBusy('')
    }
  }

  const addAllowDomains = async (raw: string) => {
    const items = raw
      .split(/[\s,;]+/)
      .map((s) => s.trim().toLowerCase().replace(/^\.+/, ''))
      .filter((s) => s.includes('.') && /^[a-z0-9._-]+$/.test(s))
    if (!items.length) {
      toast.error('请输入有效域名，例如 example.com')
      return
    }
    const existing = data?.allow ?? []
    const merged = Array.from(new Set([...existing, ...items]))
    await updateConfig('allow-add', { allow: merged }, `已放行 ${items.join(', ')}`)
    setAllowInput('')
  }

  const removeAllowDomain = async (domain: string) => {
    const next = (data?.allow ?? []).filter((d) => d !== domain)
    await updateConfig(`allow-del-${domain}`, { allow: next }, `已从白名单移除 ${domain}`)
  }

  const saveSources = async (andUpdate: boolean) => {
    const urls = sourcesText
      .split(/\r?\n/)
      .map((s) => s.trim())
      .filter(Boolean)
    const invalid = urls.find((u) => !u.startsWith('https://'))
    if (invalid) {
      toast.error(`规则源必须为 https:// 链接：${invalid}`)
      return
    }
    await updateConfig(
      'sources',
      { sources: urls },
      urls.length ? `已保存 ${urls.length} 个自定义规则源` : '已恢复默认 anti-AD 规则源',
    )
    setSourcesDirty(false)
    if (andUpdate && data?.enabled) {
      await triggerUpdate()
    }
  }

  const hourly = data?.stats?.hourly ?? []
  const maxHourly = useMemo(
    () => Math.max(1, ...hourly.map((h) => Math.max(h.queries, h.blocked))),
    [hourly],
  )
  const topList = data?.stats?.top ?? []
  const maxTop = useMemo(() => Math.max(1, ...topList.map((t) => t.count)), [topList])

  if (statusPoll.loading && !data) return <Spinner text="加载广告拦截状态…" />
  if (statusPoll.error && !data) {
    return <ErrorBox error={statusPoll.error} onRetry={statusPoll.refresh} />
  }

  const enabled = !!data?.enabled
  const paused = enabled && (data?.paused_until ?? 0) > Math.floor(Date.now() / 1000)
  const active = !!data?.active
  const updating = !!data?.list?.updating
  const ratePct = ((data?.stats?.block_rate ?? 0) * 100).toFixed(1)

  return (
    <div className="space-y-4">
      <PageHeader
        title="广告拦截"
        desc="dnsmasq 全局域名过滤 · anti-AD 规则 · 白名单与 24 小时统计"
        extra={
          <Button
            variant="secondary"
            size="sm"
            icon={<RefreshCw size={14} />}
            loading={statusPoll.loading}
            onClick={() => void statusPoll.refresh()}
          >
            刷新
          </Button>
        }
      />

      {data?.last_error && (
        <div className="flex items-start gap-2 rounded-2xl border border-amber-300/60 bg-amber-50 px-4 py-3 text-sm text-amber-800 dark:border-amber-500/30 dark:bg-amber-500/10 dark:text-amber-200">
          <AlertTriangle size={17} className="mt-0.5 shrink-0" />
          <span className="break-all">最近一次规则更新异常：{data.last_error}</span>
        </div>
      )}

      {paused && (
        <div className="flex flex-wrap items-center gap-3 rounded-2xl border border-amber-300/60 bg-amber-50 px-4 py-3 text-sm text-amber-800 dark:border-amber-500/30 dark:bg-amber-500/10 dark:text-amber-200">
          <Clock size={18} className="shrink-0" />
          <div className="min-w-0 flex-1">
            <div className="font-medium">广告拦截已临时暂停</div>
            <div className="text-xs opacity-80">
              {fmtRemaining(data!.paused_until)}（{fmtTime(data!.paused_until, true)}）
            </div>
          </div>
          <Button
            size="sm"
            variant="success"
            icon={<Play size={13} />}
            loading={busy === 'resume'}
            onClick={() => void resume()}
          >
            立即恢复
          </Button>
        </div>
      )}

      <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-4">
        <Stat
          label="状态"
          value={active ? '拦截生效中' : paused ? '已暂停' : enabled ? '加载中' : '已关闭'}
          sub={updating ? '正在更新规则…' : active ? '与 Mihomo DNS 联动' : 'dnsmasq 直通'}
          tone={active ? 'green' : paused ? 'yellow' : 'default'}
          icon={active ? <ShieldCheck size={18} /> : <ShieldBan size={18} />}
        />
        <Stat
          label="24 小时已拦截"
          value={(data?.stats?.blocked_24h ?? 0).toLocaleString()}
          sub={`拦截率 ${ratePct}%`}
          tone={(data?.stats?.blocked_24h ?? 0) > 0 ? 'green' : 'default'}
          icon={<ShieldBan size={18} />}
        />
        <Stat
          label="24 小时 DNS 查询"
          value={(data?.stats?.queries_24h ?? 0).toLocaleString()}
          sub={`活跃设备 ${data?.stats?.devices_now ?? 0} / 24h ${data?.stats?.devices_24h ?? 0} 台`}
          icon={<Activity size={18} />}
        />
        <Stat
          label="已加载规则域名"
          value={(data?.list?.domains ?? 0).toLocaleString()}
          sub={
            data?.list?.updated_at
              ? `更新于 ${fmtTime(data.list.updated_at, true)}`
              : '尚未拉取规则列表'
          }
          icon={<ListChecks size={18} />}
        />
      </div>

      <div className="grid gap-4 lg:grid-cols-2">
        <Card title="开关与临时暂停" icon={<ShieldBan size={17} />}>
          <div className="space-y-4">
            <Field
              label="启用全局广告拦截"
              inline
              hint="在 dnsmasq 层返回 NXDOMAIN，放行域名继续走 Mihomo / 上游 DNS"
            >
              <Toggle
                checked={enabled}
                onChange={toggleEnabled}
                disabled={busy === 'toggle'}
              />
            </Field>

            <div className="border-t border-slate-100 pt-3 dark:border-white/5">
              <div className="mb-2 text-xs font-medium text-slate-500 dark:text-slate-400">
                临时暂停（排查某 App 加载异常时使用，到期自动恢复）
              </div>
              <div className="flex flex-wrap gap-2">
                {PAUSE_PRESETS.map((p) => (
                  <Button
                    key={p.minutes}
                    size="sm"
                    variant="secondary"
                    icon={<Pause size={13} />}
                    loading={busy === `pause-${p.minutes}`}
                    disabled={!enabled || !!busy}
                    onClick={() => void pause(p.minutes, p.label)}
                  >
                    {p.label}
                  </Button>
                ))}
                {paused && (
                  <Button
                    size="sm"
                    variant="success"
                    icon={<Play size={13} />}
                    loading={busy === 'resume'}
                    onClick={() => void resume()}
                  >
                    立即恢复
                  </Button>
                )}
              </div>
            </div>

            <div className="border-t border-slate-100 pt-3 dark:border-white/5">
              <dl className="divide-y divide-slate-100 dark:divide-white/5">
                <KV
                  k="规则状态"
                  v={
                    <Badge tone={updating ? 'yellow' : data?.list?.domains ? 'green' : 'slate'}>
                      {updating
                        ? '正在拉取…'
                        : data?.list?.domains
                          ? `${data.list.domains.toLocaleString()} 条域名`
                          : '空'}
                    </Badge>
                  }
                />
                <KV
                  k="当前来源"
                  v={
                    <span className="break-all font-mono text-[11px]">
                      {data?.list?.source || '默认 anti-AD（每日自动更新）'}
                    </span>
                  }
                />
              </dl>
              <div className="mt-3 flex flex-wrap gap-2">
                <Button
                  size="sm"
                  variant="secondary"
                  icon={<RefreshCw size={13} />}
                  loading={busy === 'update' || updating}
                  disabled={!enabled}
                  onClick={() => void triggerUpdate()}
                >
                  立即更新规则
                </Button>
              </div>
            </div>
          </div>
        </Card>

        <Card
          title="24 小时查询与拦截趋势"
          icon={<BarChart3 size={17} />}
          extra={
            <div className="flex items-center gap-3 text-[11px] text-slate-400">
              <span className="inline-flex items-center gap-1">
                <span className="h-2 w-2 rounded-xs bg-slate-300 dark:bg-slate-600" />
                总查询
              </span>
              <span className="inline-flex items-center gap-1">
                <span className="h-2 w-2 rounded-xs bg-emerald-500" />
                已拦截
              </span>
            </div>
          }
        >
          {hourly.length === 0 ? (
            <p className="py-10 text-center text-xs text-slate-400">暂无统计数据</p>
          ) : (
            <div className="space-y-2">
              <div className="flex h-40 items-end gap-1 rounded-xl bg-slate-50/70 px-2.5 pt-4 pb-2 dark:bg-white/5">
                {hourly.map((h) => {
                  const qPct = Math.round((h.queries / maxHourly) * 100)
                  const bPct = Math.round((h.blocked / maxHourly) * 100)
                  const rate =
                    h.queries > 0 ? ((h.blocked / h.queries) * 100).toFixed(0) : '0'
                  return (
                    <div
                      key={h.start}
                      className="group relative flex h-full flex-1 flex-col items-center justify-end"
                      title={`${fmtHour(h.start)} · 查询 ${h.queries} · 拦截 ${h.blocked} (${rate}%)`}
                    >
                      <div className="relative flex h-full w-full items-end justify-center">
                        <div
                          className="w-full max-w-[14px] rounded-t bg-slate-300/80 transition-all dark:bg-slate-600/80"
                          style={{ height: `${h.queries > 0 ? Math.max(4, qPct) : 0}%` }}
                        />
                        {h.blocked > 0 && (
                          <div
                            className="absolute bottom-0 w-full max-w-[14px] rounded-t bg-emerald-500 transition-all"
                            style={{ height: `${Math.max(4, bPct)}%` }}
                          />
                        )}
                      </div>
                    </div>
                  )
                })}
              </div>
              <div className="flex justify-between px-1 font-mono text-[10px] text-slate-400">
                <span>{hourly[0] ? fmtHour(hourly[0].start) : ''}</span>
                <span>{hourly[6] ? fmtHour(hourly[6].start) : ''}</span>
                <span>{hourly[12] ? fmtHour(hourly[12].start) : ''}</span>
                <span>{hourly[18] ? fmtHour(hourly[18].start) : ''}</span>
                <span>{hourly[hourly.length - 1] ? fmtHour(hourly[hourly.length - 1].start) : ''}</span>
              </div>
              <p className="text-[11px] text-slate-400">
                悬停柱条可查看每小时明细；统计仅记录局域网客户端查询，不含路由器自身。
              </p>
            </div>
          )}
        </Card>
      </div>

      <div className="grid gap-4 lg:grid-cols-2">
        <Card title="Top 拦截域名（24h）" icon={<ShieldBan size={17} />}>
          {topList.length === 0 ? (
            <p className="py-6 text-center text-xs text-slate-400">
              {enabled ? '最近 24 小时暂无拦截记录' : '开启广告拦截后将统计高频拦截域名'}
            </p>
          ) : (
            <div className="space-y-2.5">
              {topList.map((item) => {
                const alreadyAllowed = (data?.allow ?? []).includes(item.domain.toLowerCase())
                const pct = Math.max(4, Math.round((item.count / maxTop) * 100))
                return (
                  <div key={item.domain} className="space-y-1">
                    <div className="flex items-center justify-between gap-2 text-xs">
                      <span
                        className="min-w-0 flex-1 truncate font-mono text-slate-700 dark:text-slate-200"
                        title={item.domain}
                      >
                        {item.domain}
                      </span>
                      <span className="shrink-0 font-mono text-[11px] text-slate-400">
                        {item.count.toLocaleString()}
                      </span>
                      <Button
                        size="sm"
                        variant="ghost"
                        disabled={alreadyAllowed || !!busy}
                        onClick={() => void addAllowDomains(item.domain)}
                      >
                        {alreadyAllowed ? '已放行' : '放行'}
                      </Button>
                    </div>
                    <div className="h-1.5 overflow-hidden rounded-full bg-slate-100 dark:bg-white/5">
                      <div
                        className="h-full rounded-full bg-emerald-500/80"
                        style={{ width: `${pct}%` }}
                      />
                    </div>
                  </div>
                )
              })}
            </div>
          )}
        </Card>

        <Card
          title="域名白名单"
          icon={<CheckCircle2 size={17} />}
          extra={<Badge tone="slate">{data?.allow?.length ?? 0} 条</Badge>}
        >
          <div className="space-y-3">
            <div className="flex gap-2">
              <Input
                value={allowInput}
                onChange={(e) => setAllowInput(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === 'Enter') {
                    e.preventDefault()
                    void addAllowDomains(allowInput)
                  }
                }}
                placeholder="输入误杀域名（支持空格或逗号分隔多个）"
              />
              <Button
                size="sm"
                icon={<Plus size={14} />}
                loading={busy === 'allow-add'}
                disabled={!allowInput.trim()}
                onClick={() => void addAllowDomains(allowInput)}
              >
                添加
              </Button>
            </div>
            {!data?.allow?.length ? (
              <p className="py-4 text-center text-xs text-slate-400">
                暂无白名单域名；如遇某 App 误拦，可直接从左侧 Top 列表点「放行」或在此添加。
              </p>
            ) : (
              <div className="flex flex-wrap gap-2">
                {data.allow.map((domain) => (
                  <span
                    key={domain}
                    className="inline-flex items-center gap-1.5 rounded-lg border border-slate-200/80 bg-slate-50 px-2.5 py-1 font-mono text-xs text-slate-700 dark:border-white/10 dark:bg-white/5 dark:text-slate-200"
                  >
                    {domain}
                    <button
                      type="button"
                      disabled={!!busy}
                      onClick={() => void removeAllowDomain(domain)}
                      className="rounded p-0.5 text-slate-400 hover:bg-red-50 hover:text-red-500 dark:hover:bg-red-500/15"
                      title="移除白名单"
                    >
                      <X size={12} />
                    </button>
                  </span>
                ))}
              </div>
            )}
          </div>
        </Card>
      </div>

      <Card title="规则源设置（高级）" icon={<Globe size={17} />}>
        <div className="space-y-3">
          <Field
            label="自定义 HTTPS 规则源（每行一个，留空则使用默认 anti-AD）"
            hint="支持 dnsmasq 格式（address=/domain/、local=/domain/）或纯域名列表，按顺序尝试下载"
          >
            <textarea
              value={sourcesText}
              onChange={(e) => {
                setSourcesText(e.target.value)
                setSourcesDirty(true)
              }}
              rows={3}
              spellCheck={false}
              placeholder={
                'https://anti-ad.net/anti-ad-for-dnsmasq.conf\nhttps://raw.githubusercontent.com/privacy-protection-tools/anti-AD/master/anti-ad-for-dnsmasq.conf'
              }
              className="w-full resize-y rounded-xl border border-slate-300/80 bg-slate-50 p-3 font-mono text-xs text-slate-800 outline-none focus:border-brand-500 focus:ring-2 focus:ring-brand-500/20 dark:border-white/10 dark:bg-surface-950 dark:text-slate-200"
            />
          </Field>
          <div className="flex flex-wrap gap-2">
            <Button
              size="sm"
              icon={<Save size={14} />}
              loading={busy === 'sources'}
              disabled={!sourcesDirty}
              onClick={() => void saveSources(false)}
            >
              保存规则源
            </Button>
            <Button
              size="sm"
              variant="secondary"
              icon={<RefreshCw size={14} />}
              loading={busy === 'sources' || busy === 'update'}
              disabled={!sourcesDirty && !enabled}
              onClick={() => void saveSources(true)}
            >
              保存并立即更新
            </Button>
          </div>
        </div>
      </Card>
    </div>
  )
}
