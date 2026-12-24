<script setup lang="ts">
import { computed, ref, watch, watchEffect, onMounted, onUnmounted } from 'vue'
import Activity from './Activity.vue'
import Icon from './Icon.vue'
import Inventory from './Inventory.vue'
import PortTraffic from './PortTraffic.vue'
import Monitoring from './Monitoring.vue'
import SessionTable from './SessionTable.vue'
import { useGateway, sections, link } from './data'
import { clock, date, duration, t, number, account as tunnelAccount } from './i18n'
import LanguagePicker from './LanguagePicker.vue'
import Brand from './Brand.vue'
import ReleaseBadge from './ReleaseBadge.vue'
import Problem from './Problem.vue'
import type { Session } from './auth'

defineProps<{ account?:Session, signingOut:boolean, logoutError:boolean }>()
const emit = defineEmits<{ expired:[], logout:[] }>()
const accountMenu = ref<HTMLDetailsElement>()
function hideAccount(event?: Event){
  const el=accountMenu.value
  if (el && !(event?.target instanceof Node && el.contains(event.target))) el.open=false
}
function accountFocus(event:FocusEvent){
  if (!(event.relatedTarget instanceof Node && accountMenu.value?.contains(event.relatedTarget))) hideAccount()
}
onMounted(()=>document.addEventListener('click',hideAccount))
onUnmounted(()=>document.removeEventListener('click',hideAccount))

const { current, section, id, summary, page, recent, error, problem, busy, load } = useGateway(()=>emit('expired'))
const menu = ref(false)
const filterClient = ref('')
const filterPort = ref('')
const filterUser = ref('')
const filterName = ref('')
const filterTransport = ref('')
const filterType = ref('')
const withdrawn = ref(false)
const metrics = ['clients','mappings','connections','clock'] as const
const portFilter = computed(()=>['connections','mappings','traffic'].includes(section.value))
const transports = computed(()=>summary.value?.mode==='frp'
  ? ['tcp','websocket','wss','kcp','quic','virtual','ssh']
  : ['tcp','websocket','wss','quic',...(summary.value?.native_ssh ? ['ssh'] : [])])
const login = computed(()=>section.value === 'events' ? current.value.query.get('login') : null)
const loginHistory = (id:number) => link('events',undefined,{login:id,instance:summary.value?.instance_id})
function clearLogin(){
  const filters = Object.fromEntries(current.value.query)
  delete filters.login
  delete filters.after
  return link('events',undefined,filters)
}
watchEffect(()=>{ document.title = (problem.value ? String(problem.value) : t(section.value)) + ' · rfrp' })
watch(current, route => {
  menu.value = false
  filterClient.value = route.query.get('client') || ''
  filterUser.value = route.query.get('user') ?? ''
  filterName.value = route.query.get('local_name') || ''
  filterTransport.value = route.query.get('transport') || ''
  filterType.value = route.query.get('type') || ''
  filterPort.value = route.query.get('port') || ''
  withdrawn.value = route.query.has('withdrawn')
},{immediate:true})
function apply(){
  const target = link(section.value, undefined, {
    client:filterClient.value || undefined,
    user:filterUser.value || (current.value.query.get('user')==='' ? '' : undefined),
    local_name:filterName.value || undefined,
    transport:filterTransport.value || undefined,
    type:filterType.value || undefined,
    port:portFilter.value && filterPort.value ? Number(filterPort.value) : undefined,
    withdrawn:section.value === 'connections' && withdrawn.value ? 1 : undefined,
    mapping:current.value.query.get('mapping') ?? undefined,
    login:login.value ?? undefined,
    instance:current.value.query.has('mapping') || login.value ? current.value.query.get('instance') ?? summary.value?.instance_id : undefined,
  })
  if (location.hash === target) void load()
  else location.hash = target
}
function more(first=false){
  const opts = Object.fromEntries(current.value.query.entries())
  delete opts.after
  delete opts.cursor
  if (!first && page.value?.next_cursor) opts.cursor = page.value.next_cursor
  if (!first && page.value?.next_after) opts.after = String(page.value.next_after)
  if (summary.value) opts.instance = summary.value.instance_id
  return link(section.value,id.value,opts)
}
</script>
<template>
  <div class="shell" @keydown.esc="menu=false; hideAccount()">
    <button v-if="menu" class="backdrop" :aria-label="t('menu')" @click="menu=false"></button>
    <aside :class="{open:menu}">
      <a class="logo" href="#/dashboard" @click="menu=false">
        <Brand/>
      </a>
      <nav :aria-label="t('menu')">
        <template v-for="(key,i) in sections" :key="key">
          <h3 v-if="i===0 || i===2">{{ t(i===0?'overview':'resources') }}</h3>
          <a :href="link(key)" :aria-current="section===key?'page':undefined" @click="menu=false">
            <Icon :name="key"/>{{ t(key) }}
            <small v-if="key==='connections' && summary">{{ number(summary.connections) }}</small>
          </a>
        </template>
      </nav>
      <div class="rail-footer">
        <ReleaseBadge v-if="summary" :key="summary.instance_id" :version="summary.version"/>
      </div>
    </aside>
    <main>
      <div class="bar">
        <button class="icon-btn mobile" :aria-label="t('menu')" :aria-expanded="menu" @click="menu=!menu"><Icon name="menu"/></button>
        <div class="crumb"><Icon name="server"/>{{ t('console') }}<Icon name="arrow"/><b>{{ t(section) }}</b></div>
        <span v-if="summary" class="mode">{{ t(summary.mode) }}</span>
        <LanguagePicker/>
        <details v-if="account" ref="accountMenu" class="account" @focusout="accountFocus">
          <summary :aria-label="t('accountMenu') + ' · ' + account.username"><Icon name="user"/><span>{{account.username}}</span><Icon name="arrow"/></summary>
          <div class="account-panel">
            <b>{{account.username}}</b>
            <span>{{t(account.role === 'admin' ? 'administrator' : 'readOnly')}}</span>
            <button :disabled="signingOut" @click="emit('logout')"><Icon name="exit"/>{{t('signOut')}}</button>
            <span v-if="logoutError" role="alert">{{t('signOutError')}}</span>
          </div>
        </details>
      </div>
      <Problem v-if="problem" :code="problem" :return-to="link(section)" :busy="busy" @retry="load"/>
      <div v-else class="workspace">
        <div class="title-row">
          <div class="titles">
            <h1>{{ t(section) }}</h1>
            <span v-if="summary" class="pill" :class="error?'warn':'good'"><i/>{{ t(error?'stale':'active') }}</span>
          </div>
          <div class="tools">
            <span v-if="summary">{{ t('updated') }} {{ clock(summary.sampled_at_unix_ms) }}</span>
            <button class="icon-btn" :disabled="busy" @click="load" :title="t('refresh')" :aria-label="t('refresh')">
              <Icon name="refresh" :class="{spin:busy}"/>
            </button>
          </div>
        </div>
        <div role="alert" v-if="error" class="alert">
          {{ t(error) }}
          <button v-if="error==='fail'" @click="load">{{ t('apply') }}</button>
          <a v-else :href="link(section)">{{ t('back') }}</a>
        </div>
        <div v-if="!summary && !error" class="panel empty" role="status">{{ t('loading') }}</div>
        <template v-if="summary">
          <section class="metrics" v-if="section==='dashboard'">
            <a v-for="key in metrics" :key="key" :class="['metric',key]" :href="link(key==='clock'?'monitor':key)">
              <span class="av"><Icon :name="key"/></span>
              <span>{{ t(key==='clock'?'uptime':key==='clients'?'sessions':key) }}</span>
              <strong :data-count="key">{{ key==='clock'?duration(summary.uptime_seconds):number(summary[key]) }}</strong>
              <Icon name="arrow"/>
            </a>
          </section>
          <section class="columns" v-if="section==='dashboard'"><Activity :data="summary"/></section>
          <Monitoring v-if="section==='monitor'" :data="summary"/>
          <p v-if="!summary.live" class="panel empty">{{ t('denied') }}</p>
          <template v-else-if="page">
            <section v-if="section==='dashboard'" class="columns">
              <article class="panel">
                <header><h2>{{ t('sessions') }}</h2><a class="more" :href="link('clients')">{{ t('all') }}<Icon name="next"/></a></header>
                <SessionTable compact :data="summary" :rows="page.items.slice(0,5)"/>
              </article>
              <article class="panel">
                <header><h2>{{ t('latest') }}</h2><a class="more" :href="link('events')">{{ t('all') }}<Icon name="next"/></a></header>
                <ol class="timeline" v-if="recent.length">
                  <li v-for="item in recent" :key="item.id">
                    <span :class="['event-dot',item.event]"></span>
                    <div><b>{{ t(item.event!) }}</b><span :title="item.name || item.client_id">
                      <a v-if="item.login_id" class="inline-link" :href="loginHistory(item.login_id)"
                         :aria-label="t('loginHistory')+' #'+item.login_id+' · '+(item.name || item.client_id)">{{ item.name || item.client_id }}</a>
                      <template v-else>{{ item.name || item.client_id }}</template>
                    </span></div>
                    <time>{{ clock(item.occurred_unix!*1000) }}</time>
                  </li>
                </ol>
                <p v-else class="empty">{{ t('noEvents') }}</p>
              </article>
            </section>
            <article class="panel resource" v-else>
              <header v-if="!id">
                <h2>{{ t(section==='monitor'?'sessionHealth':section) }}</h2>
                <form @submit.prevent="apply" class="filters">
                  <label v-if="section!=='traffic'"><Icon name="search"/><input name="client" :aria-label="t('client')" v-model="filterClient" :placeholder="t('client')+' ID'"/></label>
                  <template v-if="section!=='traffic'">
                    <input name="user" :aria-label="t('user')" v-model="filterUser" :placeholder="current.query.get('user')===''?t(summary.mode==='frp'?'unnamed':'globalAccess'):t('user')"/>
                    <input v-if="summary.mode==='frp' && (portFilter || section==='events' && !filterTransport)" name="local_name" :aria-label="t('localName')" v-model="filterName" :placeholder="t('localName')"/>
                    <select v-if="section==='clients' || section==='monitor' || section==='events' && !filterName && !filterType && !current.query.has('mapping')"
                            v-model="filterTransport" :aria-label="t('protocol')" name="transport">
                      <option value="">{{ t('protocol') }}</option>
                      <option v-for="protocol in transports" :key="protocol" :value="protocol">{{ protocol.toUpperCase() }}</option>
                    </select>
                  </template>
                  <select v-if="portFilter && section!=='traffic' || section==='events' && !filterTransport" id="proxy-type" name="type"
                          :aria-label="t('proxyType')" v-model="filterType">
                    <option value="">{{ t('allTypes') }}</option>
                    <option v-for="kind in Object.keys(summary.by_type)" :key="kind" :value="kind">{{ kind.toUpperCase() }}</option>
                  </select>
                  <input v-if="portFilter" name="port" :aria-label="t('port')" type="number" v-model="filterPort"
                    min="1" max="65535" :placeholder="t('port')"/>
                  <label v-if="section==='connections'"><input type="checkbox" v-model="withdrawn"/>{{ t('withdrawnOnly') }}</label>
                  <button class="primary">{{ t('filter') }}</button>
                  <a :href="link(section)" @click="filterClient=''; filterPort=''; filterName=''; filterUser=''; filterTransport=''; filterType=''; withdrawn=false">{{ t('clear') }}</a>
                </form>
              </header>
              <div v-if="login" class="login-scope" data-action="login-scope">
                <strong><Icon name="events"/>{{ t('login') }} #{{ login }}</strong>
                <a class="inline-link" :href="clearLogin()">{{ t('allLogins') }}</a>
              </div>
              <div v-if="!id && !login && current.query.has('type')" role="group" class="type-links" :aria-label="t('byType')">
                <strong>{{ current.query.get('type')?.toUpperCase() }}</strong>
                <template v-for="target in (['mappings','connections','events'] as const)" :key="target">
                  <a v-if="target!==section && !(target==='mappings' && current.query.has('mapping'))"
                     :data-type-link="target" :href="link(target,undefined,{
                      type:current.query.get('type')!,client:current.query.get('client')??undefined,
                      user:current.query.get('user')??undefined,local_name:current.query.get('local_name')??undefined,
                      mapping:current.query.get('mapping')??undefined,instance:summary.instance_id,
                      port:target==='events'?undefined:current.query.get('port')??undefined
                     })">{{ t(target) }}<Icon name="arrow"/></a>
                </template>
              </div>
              <p class="note" v-if="current.query.has('mapping')">
                {{ t('mapping') }} #{{ current.query.get('mapping') }} ·
                <a class="inline-link" :href="link(section==='events'?'connections':'events',undefined,{mapping:current.query.get('mapping')!,instance:summary.instance_id})">
                  {{ t(section==='events'?'connections':'events') }}
                </a>
              </p>
              <template v-if="section==='monitor'">
                <p class="note">{{ t(summary.mode==='native'?'nativeSession':'perSession') }}</p>
                <SessionTable monitor :data="summary" :rows="page.items"/>
              </template>
              <template v-else-if="section==='events'">
                <p class="note">{{ t('retained') }} · {{ t('discarded') }} {{ number(page.discarded) }}</p>
                <div v-if="page.items.length" class="scroll">
                  <table class="event-list"><thead><tr><th>{{ t('time') }}</th><th>{{ t('action') }}</th><th>{{ t('client') }}</th>
                    <th>{{ t('mapping') }}</th><th>{{ t('port') }}</th><th>{{ t('reason') }}</th></tr></thead>
                    <tbody><tr v-for="item in page.items" :key="item.id" :data-event="item.id" :data-login="item.login_id">
                      <td>{{ date(item.occurred_unix) }}</td>
                      <td><span :class="['event-dot',item.event]"/>{{ t(item.event!) }}</td>
                      <td :data-label="t('client')">{{ item.client_id }}<small>{{ tunnelAccount(item) }}</small>
                        <a v-if="item.login_id && !login" class="login-link" :href="loginHistory(item.login_id)">
                          {{ t('login') }} #{{ item.login_id }} <Icon name="arrow"/>
                        </a>
                      </td>
                      <td :data-label="t('mapping')"><a v-if="item.name" :href="link('connections',undefined,{mapping:item.resource_id,instance:summary.instance_id})">{{ item.name }} #{{ item.resource_id }}</a><span v-else>—</span><small>{{ item.type?.toUpperCase() }}</small></td>
                      <td :data-label="t('port')" :class="{absent:!item.port}">{{ item.port ?? '—' }}</td>
                      <td :data-label="t('reason')" :class="{absent:!item.disconnect_reason}">{{ item.disconnect_reason?t(item.disconnect_reason):'—' }}</td>
                    </tr></tbody>
                  </table>
                </div>
                <p class="empty" v-else>{{ t('noEvents') }}</p>
              </template>
              <PortTraffic v-else-if="section==='traffic'" :rows="page.portRows ?? []" :instance="summary.instance_id"/>
              <Inventory v-else :key="section+'-'+id" :resource="section" :page="page" :data="summary" :id="id" :proxy-type="current.query.get('type')"/>
              <footer v-if="!page.connection && !page.lastKnown">
                {{ t('count') }} {{ page.portRows?.length ?? page.items.length }}
                <a v-if="current.query.has('cursor') || current.query.has('after')" :href="more(true)">{{ t('first') }}</a>
                <a class="more" rel="next" v-if="page.next_cursor || page.next_after" :href="more()">{{ t('next') }}<Icon name="next"/></a>
              </footer>
            </article>
          </template>
        </template>
      </div>
    </main>
  </div>
</template>
