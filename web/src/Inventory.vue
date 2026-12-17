<script setup lang="ts">
import { computed } from 'vue'
import { link, type Summary, type Page, type Row, type Resource } from './data'
import { t, date, bytes, type Word } from './i18n'
import Icon from './Icon.vue'
import SessionTable from './SessionTable.vue'
import DiagnosticsPanel from './DiagnosticsPanel.vue'

const props = defineProps<{data:Summary; page:Page; resource:Resource; id?:number; proxyType?:string|null}>()
const visible = computed(()=>props.id ? (props.resource==='clients' ? 'mappings' : 'connections') : props.resource)
const selected = computed(()=>props.page.connection ?? props.page.mapping ?? props.page.client)
const pinned = computed(()=>({instance:props.data.instance_id}))
const cap = (row:Row,up:boolean) => bytes(up ? row.traffic?.sent_plain ?? row.traffic?.sent_framed : row.traffic?.received_plain ?? row.traffic?.received_framed)
const tls = (enabled?:boolean) => enabled == null ? '—' : t(enabled ? 'yes':'no')
const facts = computed(()=>{
  const r=selected.value
  if (!r) return []
  const values:[Word,string|number|undefined][] = [
    ['client', r.client_id], ['session', r.run_id], ['user',r.user], ['opened', date(r.since_unix)],
  ]
  if (props.page.connection || props.page.mapping) {
    values.push(['mapping',r.proxy ?? r.name],['port',r.port ?? t('private')],['type',r.type?.toUpperCase()])
  }
  if (props.page.connection) {
    values.push(['access',r.peer],['up',cap(r,true)],['down',cap(r,false)],['logId',r.flow_id])
  }
  if (props.page.client) {
    const c=props.page.client
    values.push(['protocol', [c.transport_protocol?.toUpperCase() ?? 'TCP', c.wire_protocol].filter(Boolean).join(' ')],
      ['tls',tls(c.transport_tls ?? props.data.native_tls)],['pool', c.pool_policy ? (c.idle_work_connections ?? 0)+' / '+c.pool_count : undefined])
  }
  return values.filter(([,v])=>v!=null)
})
</script>
<template>
  <article class="panel" v-if="id && selected">
    <header><h2>{{ t(page.connection?'chain':'detail') }} <span class="muted">#{{ id }}</span></h2>
      <div class="history-links">
        <a v-if="page.client" class="more" data-action="login-history"
          :href="link('events',undefined,{login:page.client.id,instance:data.instance_id})">
          <Icon name="events"/>{{ t('loginHistory') }} #{{ page.client.id }}
        </a>
        <a class="more" data-action="client-history" :href="link('events',undefined,{client:selected.client_id,user:selected.user,instance:data.instance_id})">
          {{ t('allLogins') }}<Icon name="next"/>
        </a>
      </div>
    </header>
    <div class="chain">
      <a v-if="page.client" :href="link('clients',page.client.id,pinned)"><Icon name="clients"/>{{ page.client.client_id }}</a>
      <span v-else>{{ selected.client_id }}</span>
      <template v-if="page.mapping || page.connection">
        <Icon name="arrow"/>
        <a v-if="page.mapping" :href="link('mappings',page.mapping.id,pinned)"><Icon name="mappings"/>{{ page.mapping.name }}</a>
        <span v-else class="warn">{{ t('original') }} #{{ page.connection?.mapping_id }}</span>
      </template>
      <template v-if="page.connection"><Icon name="arrow"/><b><Icon name="connections"/>{{ page.connection.peer }}</b></template>
    </div>
    <dl class="grid-data">
      <div v-for="[k,v] in facts" :key="k"><dt>{{ t(k) }}</dt><dd>{{ v }}</dd></div>
    </dl>
    <DiagnosticsPanel v-if="page.diagnostics" :page="page" :diagnostics="page.diagnostics" :row="selected"/>
    <footer v-if="page.mapping || page.connection" class="detail-actions">
      <a v-if="selected.port" class="more" data-action="port" :href="link('connections',undefined,{port:selected.port})">{{ t('newPage') }}<Icon name="next"/></a>
      <a v-if="page.mapping || selected.mapping_id" class="more" data-action="mapping-history"
        :href="link('events',undefined,{mapping:page.mapping?.id ?? selected.mapping_id,instance:data.instance_id})">{{ t('mapEvents') }}<Icon name="events"/></a>
      <a v-if="selected.local_name" class="more" data-action="siblings"
        :href="link('connections',undefined,{local_name:selected.local_name,user:selected.user??''})">{{ t('siblings') }}<Icon name="connections"/></a>
      <a v-if="selected.local_name" class="more" data-action="local-history"
        :href="link('events',undefined,{local_name:selected.local_name,user:selected.user??'',instance:data.instance_id})">{{ t('localHistory') }}<Icon name="events"/></a>
    </footer>
  </article>
  <template v-if="!page.connection">
    <header v-if="id"><h2>{{ t(visible) }}</h2></header>
    <SessionTable v-if="visible==='clients'" :data="data" :rows="page.items"/>
    <p v-else-if="!page.items.length" class="empty">{{ t(visible==='connections' && (page.mapping?.type==='xtcp' || proxyType==='xtcp')?'directOnly':'empty') }}</p>
    <div v-else class="scroll"><table class="inventory">
      <thead><tr>
        <th>{{ t(visible==='mappings'?'name':'connection') }}</th><th>{{ t('port') }}</th>
        <th>{{ t('type') }}</th><th>{{ t('client') }}</th>
        <th>{{ t(visible==='mappings'?'status':'bytes') }}</th><th>{{ t('opened') }}</th><th></th>
      </tr></thead>
      <tbody><tr v-for="r in page.items" :key="r.id" :data-id="r.id">
        <td><a :href="link(visible,r.id,pinned)" class="row-link">
          <span class="av" :class="visible"><Icon :name="visible"/></span>
          <span class="truncate">{{ r.name ?? r.proxy }}<small>{{ r.peer || '#'+r.id }}</small></span>
        </a></td>
        <td :data-label="t('port')"><a v-if="r.port" :href="link('connections',undefined,{port:r.port})" class="port">{{ r.port }}</a>
          <span v-else class="muted">{{ t('private') }}</span></td>
        <td><a class="tag" :href="link(visible,undefined,{type:r.type,instance:data.instance_id})">{{ r.type?.toUpperCase() }}</a><small>{{ r.http_version }}</small></td>
        <td :data-label="t('client')">{{ r.client_id }}<small>{{ r.user }}</small></td>
        <td v-if="visible==='mappings'" :data-label="t('status')"><span class="pill" :class="r.draining?'warn':'good'"><i/>{{ t(r.draining?'drain':'active') }}</span></td>
        <td v-else :data-label="t('bytes')">{{ cap(r,true) }} / {{ cap(r,false) }}<small v-if="r.type==='sudp'">{{ t('frames') }}</small></td>
        <td :data-label="t('opened')">{{ date(r.since_unix) }}</td>
        <td><a :href="link(visible,r.id,pinned)" :aria-label="t('detail')"><Icon name="arrow"/></a></td>
      </tr></tbody>
    </table></div>
  </template>
</template>
