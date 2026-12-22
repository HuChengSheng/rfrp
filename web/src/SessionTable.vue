<script setup lang="ts">
import { link, type Row, type Summary } from './data'
import { t, number, duration, date, lang, since, account, workMode } from './i18n'
import Icon from './Icon.vue'
defineProps<{ data:Summary; rows:Row[]; monitor?:boolean; compact?:boolean }>()
const short = (s:string) => s.length > 14 ? s.slice(0,8)+'…'+s.slice(-4) : s
</script>
<template>
  <div class="scroll" v-if="rows.length">
    <table class="sessions">
      <thead><tr>
        <th>{{ t('client') }}</th><th>{{ t('status') }}</th>
        <th v-if="!compact">{{ t('protocol') }}</th>
        <th>{{ t('pool') }}</th>
        <template v-if="monitor && data.mode==='frp'">
          <th>{{ t('heartbeat') }}</th><th>{{ t('wait') }}</th>
          <th>{{ t('timeout') }}</th><th>{{ t('rejects') }}</th>
        </template>
        <template v-if="monitor && data.mode==='native'">
          <th>{{ t('hits') }}</th><th>{{ t('demand') }}</th><th>{{ t('uptime') }}</th>
        </template>
        <th v-if="monitor">{{ t('expiring') }}</th>
        <th v-else>{{ compact?t('uptime'):t('since') }}</th>
        <th aria-hidden="true"></th>
      </tr></thead>
      <tbody>
        <tr v-for="row in rows" :key="row.id" :data-id="row.id">
          <td><a class="row-link" :href="link('clients',row.id,{instance:data.instance_id})">
            <span class="av"><Icon name="clients"/></span>
            <span class="truncate">{{ row.client_id }}<small :title="row.run_id">{{ account(row) || short(row.run_id) }}</small></span>
          </a></td>
          <td><span class="pill good"><i/>{{ t('online') }}</span></td>
          <td v-if="!compact" :data-label="t('protocol')">{{ row.transport_protocol?.toUpperCase() ?? 'TCP' }} {{ row.wire_protocol }}<small v-if="workMode(row)">{{ workMode(row) }}</small></td>
          <td :data-label="t('pool')">{{ row.pool_policy ? number(row.idle_work_connections)+' / '+number(row.pool_count) : '—' }}
            <small class="warn" v-if="row.pool_policy?.pending">{{ t('pending') }}</small>
            <small v-else-if="(row.pool_policy?.requested ?? 0) > (row.pool_count ?? 0)">{{ t('limited') }}</small>
            <small v-else-if="data.mode==='native' && row.pool_policy">{{ t(row.pool_policy.automatic ? 'autoPool' : 'fixedPool') }}</small>
          </td>
          <template v-if="monitor && data.mode==='frp'">
            <td :data-label="t('heartbeat')" :class="{warn:(row.monitor?.heartbeat_remaining_ms ?? Infinity)<5000}">{{ row.monitor?.heartbeat_age_ms != null ? since(row.monitor.heartbeat_age_ms/1000) : '—' }}</td>
            <td :data-label="t('wait')" :class="{warn:row.monitor?.waiting}">{{ number(row.monitor?.waiting) }}</td>
            <td :data-label="t('timeout')" :class="{warn:row.monitor?.timeouts}">{{ number(row.monitor?.timeouts) }}</td>
            <td :data-label="t('rejects')" :class="{warn:row.monitor?.registration_rejections}">{{ number(row.monitor?.registration_rejections) }}</td>
          </template>
          <template v-if="monitor && data.mode==='native'">
            <td :data-label="t('hits')">{{ number(row.prewarmed_connections) }}</td>
            <td :data-label="t('demand')">{{ number(row.on_demand_connections) }}</td>
            <td :data-label="t('uptime')">{{ duration(Math.max(0,data.sampled_at_unix_ms/1000-row.since_unix)) }}</td>
          </template>
          <td v-if="monitor" :data-label="t('expiring')">{{ row.monitor?.expires_unix ? new Date(row.monitor.expires_unix*1000).toLocaleDateString(lang) : '—' }}</td>
          <td v-else :data-label="t(compact?'uptime':'since')">{{ compact ? duration(Math.max(0,data.sampled_at_unix_ms/1000-row.since_unix)) : date(row.since_unix) }}</td>
          <td><a :href="link('clients',row.id,{instance:data.instance_id})" :aria-label="t('detail')"><Icon name="arrow"/></a></td>
        </tr>
      </tbody>
    </table>
  </div>
  <p class="empty" v-else>{{ t('noClients') }}</p>
</template>
