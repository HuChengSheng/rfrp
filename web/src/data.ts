import { computed, ref, onUnmounted } from 'vue'
import type { Word } from './i18n'
import type { Diagnostics, Udp } from './diagnostics'

export const sections = ['dashboard','monitor','clients','mappings','connections','traffic','events'] as const
export type Section = typeof sections[number]
export type Resource = 'clients'|'mappings'|'connections'
type Compression = 'off'|'auto'|'on'
export type Sample = [number, number, number, number]
type Period = { leased:number, unleased:number|null }
export interface CertificatePeriod {
  listener:'transport'|'web'|'metrics'|'vhost'
  not_before_unix:number|null
  not_after_unix:number|null
}
export interface Summary {
  version:string
  instance_id:string
  sampled_at_unix_ms:number
  mode:'frp'|'native'
  live:boolean
  native_tls?:boolean
  native_ssh?:boolean
  certificate_periods?:CertificatePeriod[]|null
  uptime_seconds:number
  clients:number
  mappings:number
  connections:number
  by_type:Record<string,{proxies:number,connections:number}>
  mapping_limit?:number
  ports?:{tcp:Period,udp:Period}
  udp_sources?:number
  udp_drops?:number
  udp_expired?:number
  up:number
  down:number
  workers:number
  tasks:number
  queue:number
  samples:Sample[]
  plugins?:{items:{index:number,name:string,op:string,active:number,ok:number,modified:number,rejected:number,
    failed:number,timed_out:number,busy:number,cancelled:number,last_problem:string,last_http_status?:number,
    last_ms?:number}[],pending_close:number,max_pending_close:number,dropped_close:number,next_after?:number}
}
export interface Row {
  id:number
  client_id:string
  user?:string|null
  auth_method?:'token'|'mtls'|'oidc'
  allow_ports?:string[]
  allow_ports_truncated?:boolean
  run_id:string
  since_unix:number
  pool_count?:number
  idle_work_connections?:number
  prewarmed_connections?:number
  on_demand_connections?:number
  pool_policy?:{requested?:number,limit:number,pending:boolean,dynamic:boolean,automatic?:boolean,revision?:number,limit_revision?:number}
  multiplexed?:boolean
  multiplex?:boolean
  default_multiplex?:boolean
  work_mode?:'independent'|'multiplexed'|'mixed'|'none'
  shared_http?:boolean
  ssh_auth?:string
  udp?:Udp
  transport_protocol?:string
  transport_tls?:boolean
  wire_protocol?:string
  monitor?:{heartbeat_age_ms?:number, heartbeat_remaining_ms?:number, heartbeat_timeout?:number,
    waiting?:number, timeouts?:number, registration_rejections?:number, expires_unix?:number}
  type?:string
  local_name?:string
  name?:string
  proxy?:string
  mapping_id?:number
  port?:number
  peer?:string
  visitor_client_id?:string
  routes?:{host?:string,path?:string,connect_port?:number,balance?:'round_robin'|'least_conn'|'ip_hash',weight?:number,state:'healthy'|'unhealthy'|'pending'|'unchecked'}[]
  draining?:boolean
  compression_enabled?:boolean
  compression?:Compression
  private_path?:'direct'|'relay'|'pending'
  access_compression?:Compression
  provider_compression?:Compression
  flow_id?:string
  http_version?:string
  http_kind?:string
  closed_unix?:number
  traffic?:{sent_plain?:number,received_plain?:number,sent_framed?:number,received_framed?:number}
  event?:'connected'|'disconnected'|'registered'|'withdrawn'
  occurred_unix?:number
  disconnect_reason?:'heartbeat_timeout'|'session_replaced'|'yamux_ack_timeout'|'yamux_write_timeout'
  resource_id?:number
  login_id?:number
}
export interface Page {
  lastKnown?:boolean
  portRows?:PortRow[]
  diagnostics?:Diagnostics
  items:Row[]
  instance_id:string
  client?:Row
  mapping?:Row
  connection?:Row
  next_cursor?:string
  next_after?:number
  discarded?:number
}
export interface PortRow {
  type:string
  port:number
  traffic:{up:number,down:number,active:number,completed:number,mappings:number}
}

type Options = Record<string, string|number|undefined>
export function link(section:Section, id?:number, options:Options = {}) {
  const query = new URLSearchParams()
  for (const [k,v] of Object.entries(options)) if (v !== undefined) query.set(k,String(v))
  return '#/' + section + (id ? '/' + id : '') + (query.size ? '?' + query : '')
}
function route() {
  const fragment = location.hash.slice(2)
  const separator = fragment.indexOf('?')
  const path = separator < 0 ? fragment : fragment.slice(0,separator)
  const query = new URLSearchParams(separator < 0 ? '' : fragment.slice(separator+1))
  const [name, value, extra] = path.split('/')
  const section = sections.find(s => s === name) ?? 'dashboard'
  const id = value && ['clients','mappings','connections'].includes(section)
    && /^[1-9]\d*$/.test(value) && Number.isSafeInteger(+value) ? +value : undefined
  // A damaged detail URL must never turn into an unfiltered list.
  const invalid = !!location.hash && !location.hash.startsWith('#/')
    || !!name && !sections.some(key=>key===name)
    || extra !== undefined || (!!value && id === undefined)
    || query.getAll('instance').length > 1 || query.get('instance') === ''
  return {section, id, query, invalid}
}

async function read<T>(url:string, signal:AbortSignal):Promise<T> {
  const res = await fetch(url,{signal,cache:'no-store',credentials:'same-origin',redirect:'error',
    headers:{'X-Rfrp-Console':'1'}})
  if (!res.ok) throw res.status
  return res.json()
}

export function useGateway(expired:()=>void) {
  const current = ref(route())
  const summary = ref<Summary>()
  const page = ref<Page>()
  const recent = ref<Row[]>([])
  const busy = ref(false)
  const error = ref<Word>()
  const problem = ref<403|404|503>()
  const refreshMs = 5000
  const section = computed(()=>current.value.section)
  const id = computed(()=>current.value.id)
  let pending:AbortController|undefined
  let timer = 0
  // Keep only the selected row in memory. Never reuse a snapshot across gateway instances.
  let prior: {instance:string,row:Row}|undefined

  async function load() {
    pending?.abort()
    const controller = new AbortController()
    pending = controller
    const {signal} = controller
    const timeout = window.setTimeout(()=>controller.abort(),10000)
    busy.value = true
    const {section:s,id:n,query,invalid} = current.value
    try {
      if (invalid) throw 404
      const data = await read<Summary>('/console/api/overview',signal)
      const expected = query.get('instance')
      if (expected && expected !== data.instance_id) throw 409
      const filter = new URLSearchParams()
      const events = s === 'events'
      if (s !== 'dashboard') {
        const keys = s==='traffic' ? ['after','port'] : n ? ['cursor'] : events ? ['after','client','user','mapping','login','local_name','transport','type']
          : ['client','user','port','mapping','withdrawn','cursor','local_name','transport','type']
        for (const key of keys) if (query.has(key)) filter.set(key,query.get(key)!)
      }
      if (!events && s!=='traffic') filter.set('instance',data.instance_id)
      const login = query.get('login')
      if (login !== null && (!events || query.getAll('login').length !== 1 ||
          !/^[1-9]\d*$/.test(login) || !Number.isSafeInteger(+login))) throw 409
      const url = s === 'dashboard' || s === 'monitor' ? '/console/api/monitor'
        : events ? '/console/api/events' : n ? '/console/api/detail/'+s+'/'+n : '/console/api/live/'+s
      async function resource():Promise<Page> {
        if (s==='traffic') {
          const usage = await read<{items:PortRow[],instance_id:string,next_after?:number}>('/console/api/traffic?'+filter, signal)
          return {...usage,items:[],portRows:usage.items}
        }
        try {
          return await read<Page>(url+'?'+filter,signal)
        } catch (e) {
          if (e!==404 || s!=='connections' || !n || pending!==controller) throw e
          const row = prior?.instance===data.instance_id && prior.row.id===n ? prior.row : undefined
          return {instance_id:data.instance_id, items:[], connection:row, lastKnown:true}
        }
      }
      const [list,history] = data.live ? await Promise.all([
        resource(),
        s === 'dashboard' ? read<Page>('/console/api/events',signal) : undefined,
      ]) : []
      if (pending !== controller) return
      if (list && list.instance_id !== data.instance_id || history && history.instance_id !== data.instance_id) throw 409
      if (n && list && !list.lastKnown && (list.connection ?? list.mapping ?? list.client)?.id !== n) throw 409
      if (login && list?.items.some(row=>row.login_id !== +login)) throw 409
      if ((n || query.has('mapping') || login) && list && !expected) {
        // Pin a manually entered detail URL before it can be refreshed.
        query.set('instance',data.instance_id)
        window.history.replaceState(null,'',link(s,n,Object.fromEntries(query)))
      }
      summary.value = data
      page.value = list
      if (list?.connection) prior = {instance:list.instance_id,row:list.connection}
      recent.value = history?.items.slice(0,6) ?? []
      problem.value = undefined
      error.value = undefined
    } catch (e) {
      if (pending !== controller) return
      if (e===401) { expired(); return }
      problem.value = e===404 ? 404 : e===403 ? 403 : e===503 || typeof e !== 'number' ? 503 : undefined
      error.value = e===409 ? 'changed' : e===404 ? 'missing' : e===403 ? 'denied' : 'fail'
      if (error.value !== 'fail') {
        prior = undefined
        page.value = undefined
        recent.value = []
        summary.value = undefined
      }
    } finally {
      clearTimeout(timeout)
      if (pending === controller) busy.value = false
    }
  }
  function navigate() {
    const next = route()
    const showingConnections = section.value==='connections' || section.value==='mappings' && !!id.value
    const row = showingConnections && next.section==='connections' && next.id ?
      page.value?.items.find(item=>item.id===next.id) : undefined
    prior = row && page.value ? {row,instance:page.value.instance_id} : undefined
    current.value = next
    page.value = undefined
    problem.value = undefined
    error.value = undefined
    recent.value = []
    window.scrollTo(0,0)
    schedule()
    void load()
  }
  function schedule() {
    clearInterval(timer)
    if (document.hidden || !['dashboard','monitor'].includes(section.value)) return
    timer = window.setInterval(() => {
      if (!busy.value && !document.hidden && !['missing','changed','denied'].includes(error.value ?? '')) {
        void load()
      }
    }, refreshMs)
  }
  function visibility() {
    schedule()
    if (!document.hidden && ['dashboard','monitor'].includes(section.value)) void load()
  }
  window.addEventListener('hashchange',navigate)
  document.addEventListener('visibilitychange',visibility)
  onUnmounted(()=>{
    window.removeEventListener('hashchange',navigate)
    document.removeEventListener('visibilitychange',visibility)
    pending?.abort()
    pending = undefined
    clearInterval(timer)
  })
  schedule()
  void load()
  return {current, section, id, summary, page, recent, busy, problem, error, load}
}
