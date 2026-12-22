import { lang, t, number, type Word } from './i18n'
import type { Row, Page } from './data'

export interface Udp {
  active_sources:number
  dropped_packets:number
  expired_sources:number
  source_limit?:number
  packet_limit?:number
  session_limit?:number
  drops?:Record<string,number>
}

export interface Diagnostics {
  session?: {
    proxy_limit?:number; proxies_used?:number; ports_used?:number; port_limit?:number
    certificate_expires_unix?:number; ssh_signature?:string
    pending_work_requests?:number; fulfilled_work_requests?:number; timed_out_work_requests?:number
    cancelled_work_requests?:number; rejected_work_connections?:number; stale_work_connections?:number
    heartbeat?: {started:boolean, accepted:number, rejected:number,timeout_seconds?:number,
      last_accepted_ms_ago?:number,remaining_ms?:number}
    keepalive?: {interval_seconds:number,timeout_seconds:number,sent:number,acknowledged:number,
      pending_ms?:number,last_ack_ms_ago?:number}
    registrations?: {accepted:number,rejected:number,withdrawn:number,
      last_rejection?:{name?:string,reason:string,occurred_unix:number}}
  }
  work?: {work_id?:number,scope?:string,compression?:boolean,encryption?:boolean,streams?:number,
    sent_decoded:number,sent_encoded:number,received_decoded:number,received_encoded:number}
  backend?: {source:'client',status:string,scope:string,address?:string,error?:string,received_unix?:number}
  xtcp?: {attempts:number,successes:number,failures:number,
    last?:{success:boolean,protocol:string,mode:number,index:number,elapsed_ms:number}}
}

type Datum = string | number | null | undefined
type Item = [Word,Datum,boolean?]
export type Group = { title:Word; fields:Item[]; note?:Word }
const bool = (v:boolean) => t(v?'yes':'no')
const ms = (v?:number) => v == null ? '—' : number(v)+' ms'
const seconds = (v:number) => number(v)+' '+t('sec')
const timestamp = (value?:number) => value ? new Date(value*1000).toLocaleString(lang.value, {hour12:false}) : undefined
const usage = (used:number,limit?:number) => number(used)+' / '+(limit==null?t('noLimit'):number(limit))
const pair = (a:number,b:number) => number(a)+' / '+number(b)
const exactBytes = (v?:number) => v == null ? undefined : number(v)+' B'
const errors:Record<string,Word> = {
  refused:'refused', timeout:'timedOut', unreachable:'unreachable', resolve_failed:'resolveFailed',
  bind_failed:'bindFailed', send_failed:'sendFailed', port_in_use:'portBusy', port_limit:'portLimit',
  port_not_allowed:'portDenied', name_conflict:'nameConflict', no_available_port:'noPort',
  session_limit:'sessionLimit', gateway_limit:'gatewayLimit', response_too_large:'responseLimit',
  plugin:'pluginDenied', invalid_registration:'invalidReg',
}
const reason = (code:string) => Object.hasOwn(errors,code) ? t(errors[code]) : code

export function groups(page:Page, d:Diagnostics, selected:Row): Group[] {
  const groups:Group[] = []
  function add(title:Word, items:Item[], note?:Word) {
    const fields = items.filter(([,v])=>v!=null)
    if (fields.length) groups.push({title,fields,note})
  }
  const client = page.client
  const s = d.session
  const work = d.work
  const backend = d.backend
  const r = s?.registrations
  const hb = s?.heartbeat
  const ka = s?.keepalive
  const pool = client?.pool_policy
  const id = page.mapping?.id ?? selected.mapping_id

  if (id) {
    add('mapping',[
      ['mappingId','#'+id],['localName',selected.local_name],
      ['status',selected.closed_unix || page.lastKnown ? undefined :
        !page.mapping?t('original'):page.mapping.draining?t('drain'):t('active'), !page.mapping],
      ['compression',selected.private_path ? undefined :
        selected.compression ?? (selected.compression_enabled!=null ? bool(selected.compression_enabled) : undefined)],
      ['protocol',selected.http_version],['httpKind',selected.http_kind?.toUpperCase()],
    ])
  }
  if (selected.private_path) {
    const path = selected.private_path
    add('compression',[
      ['privatePath',t(path==='direct'?'directPath':path==='relay'?'relayPath':'pending')],
      ['accessPolicy',selected.access_compression],
      ['providerPolicy',path==='relay' ? selected.provider_compression : undefined],
    ])
  }
  if (backend) {
    const title = backend.scope==='latest'?'lastDial':backend.scope==='work_stream'?'sharedTarget':'target'
    add(title,[
      ['status',backend.status==='unreported'?t('unreported'):backend.status==='datagram_sent'?t('sentOnly'):
        backend.error?reason(backend.error):backend.status==='connected'?t('dialOk'):t('dialFailed'),backend.status==='failed'],
      ['backendAddress',backend.address],['reportedAt',timestamp(backend.received_unix)],
    ], backend.source==='client' && backend.status!=='unreported' ? 'reported' : undefined)
  } else if (selected.type==='xtcp') {
    add('backend',[['status',t('directOnly')]])
  }
  if (d.xtcp) {
    const x = d.xtcp, last = x.last
    add('negotiation',[
      ['attempts',x.attempts],['calls',pair(x.successes,x.failures)],['protocol',last?.protocol.toUpperCase()],
      ['strategy',last?last.mode+' / '+last.index:undefined],['latency',last?ms(last.elapsed_ms):undefined],
      ['outcome',last?t(last.success?'dialOk':'dialFailed'):undefined, last && !last.success]
    ],'providerReport')
  }
  if (selected.traffic) {
    const a = selected.traffic
    add('transfer',[
      ['up',exactBytes(a.sent_plain)],['down',exactBytes(a.received_plain)],
      ['framesUp',exactBytes(a.sent_framed)],['framesDown',exactBytes(a.received_framed)]
    ], selected.type==='sudp'?'sudpNote':selected.type==='udp'?'udpNote':
       selected.type==='https'?'httpsNote':selected.type==='http' || selected.type==='tcpmux'?'httpNote':undefined)
  }
  if (work) {
    add(work.work_id!=null?'work':'closedWork',[
      ['workId',work.work_id!=null?'#'+work.work_id:undefined],['streams',work.streams],
      ['compression',work.compression==null?undefined:bool(work.compression)],
      ['encryption',work.encryption==null?undefined:bool(work.encryption)],
      ['encodedUp',pair(work.sent_decoded,work.sent_encoded)+' B'],
      ['encodedDown',pair(work.received_decoded,work.received_encoded)+' B'],
    ],work.scope==='work_stream'?'sharedWork':'workNote')
  }
  if (page.mapping?.udp) {
    const u = page.mapping.udp
    add('sessionPort',[
      ['sources',usage(u.active_sources,u.source_limit)],['packetLimit',exactBytes(u.packet_limit)],
      ['expired',u.expired_sources],['dropped',u.dropped_packets,u.dropped_packets>0],
    ])
    const drops = u.drops
    if (drops) {
      const keys:Record<string, Word> = {proxy_limit:'proxyFull',session_limit:'sessionFull',
        request_too_large:'requestSize', reply_too_large:'replySize',unknown_source:'unknownSource',
        address_mismatch:'addressMismatch',send_error:'sendFailed'}
      add('dropReasons',Object.entries(keys).map(([k,name])=>[name,drops[k],drops[k]>0]))
    }
  }
  if (client && s) {
    const primary = !page.connection && !page.mapping
    add('sessionHealth',[
      ['expiring',timestamp(s.certificate_expires_unix),!!s.certificate_expires_unix && s.certificate_expires_unix*1000<Date.now()],
      ['multiplexed',client.multiplexed==null?undefined:bool(client.multiplexed)],
      ['muxDefault',client.default_multiplex==null?undefined:bool(client.default_multiplex)],
      ['sshAuth',client.ssh_auth],['signature',s.ssh_signature],
      ['quota',s.proxies_used!=null?usage(s.proxies_used,s.proxy_limit):undefined],
      ['portQuota',s.ports_used!=null?usage(s.ports_used,s.port_limit):undefined],
      ['sources',client.udp?usage(client.udp.active_sources,client.udp.session_limit):undefined],
      ['dropped',client.udp?.dropped_packets],
    ])
    if (primary && r) {
      const last=r.last_rejection
      add('registrations',[
        ['registered',r.accepted],['rejects',r.rejected,r.rejected>0],['withdrawn',r.withdrawn],
        ['name',last?.name],['reason',last?reason(last.reason):undefined,true],['time',timestamp(last?.occurred_unix)]
      ])
    }
    if (primary && hb) {
      add('heartbeats',[
        ['heartbeat_timeout',!hb.started?t('pending'):hb.timeout_seconds==null?t('no'):seconds(hb.timeout_seconds)],
        ['accepted',hb.accepted],['rejected',hb.rejected,hb.rejected>0],
        ['heartbeatAge',ms(hb.last_accepted_ms_ago)],['remaining',ms(hb.remaining_ms)]
      ])
    }
    if (primary && ka) {
      add('keepalive',[
        ['period',seconds(ka.interval_seconds)],['timedOut',seconds(ka.timeout_seconds)],
        ['sentAck',pair(ka.sent,ka.acknowledged)],['ackAge',ms(ka.last_ack_ms_ago)],
        ['pending',ms(ka.pending_ms)]
      ])
    }
    if (primary && pool) {
      add('poolTitle',[
        ['autoPool',client.auth_method ? bool(!!pool.automatic) : undefined],
        ['requested',number(pool.requested)],['limit',pool.limit],['pool',pair(client.idle_work_connections??0,client.pool_count??0)],
        ['hits',client.prewarmed_connections],['demand',client.on_demand_connections],
        ['dynamic',pool.pending?t('pending'):bool(pool.dynamic)],['revision',pool.revision],['limitRevision',pool.limit_revision],
        ['wait',s.pending_work_requests],['fulfilled',s.fulfilled_work_requests],['timeout',s.timed_out_work_requests],
        ['cancelled',s.cancelled_work_requests],['workRejected',s.rejected_work_connections],['staleWork',s.stale_work_connections],
      ])
    }
  }
  return groups
}
