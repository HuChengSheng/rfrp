<script setup lang="ts">
import { computed } from 'vue'
import { type Summary } from './data'
import { bytes, t, number, duration } from './i18n'
import Icon from './Icon.vue'
import CertificateStatus from './CertificateStatus.vue'
const props = defineProps<{data:Summary}>()
const details = computed(()=>[
  [t('uptime'),duration(props.data.uptime_seconds)], [t('workers'),number(props.data.workers)],
  [t('tasks'),number(props.data.tasks)], [t('queue'),number(props.data.queue)],
  [t('clientCount'),number(props.data.clients)], [t('max'),props.data.mapping_limit == null ? '—' : number(props.data.mapping_limit)]
])
</script>
<template>
  <div class="columns monitoring">
    <article class="panel">
      <header><h2><Icon name="server"/>{{ t('server') }}</h2><span class="muted">rfrps · v{{ data.version }}</span></header>
      <dl class="grid-data"><div v-for="[k,v] in details" :key="k"><dt>{{ k }}</dt><dd>{{ v }}</dd></div></dl>
      <footer>{{ t('instance') }} <code>{{ data.instance_id }}</code></footer>
    </article>
    <article class="panel">
      <header><h2>{{ t('income') }}</h2><a v-if="data.live" class="more" href="#/traffic">{{ t('traffic') }}<Icon name="next"/></a></header>
      <div class="volume">
        <div><Icon name="up"/>{{ t('up') }}<strong>{{ bytes(data.up) }}</strong></div>
        <div><Icon name="down"/>{{ t('down') }}<strong>{{ bytes(data.down) }}</strong></div>
      </div>
      <p v-if="data.mode==='frp'" class="note">{{ t('totals') }}</p>
    </article>
    <article class="panel" v-if="data.mode==='frp'">
      <header><h2>{{ t('sessionPort') }}</h2></header>
      <dl class="grid-data">
        <div v-for="key in (['tcp','udp'] as const)" :key="key">
          <dt>{{ key.toUpperCase() }} · {{ t('leased') }}</dt>
          <dd>{{ number(data.ports?.[key].leased) }}</dd>
          <small>{{ t('free') }} {{ data.ports?.[key].unleased == null ? t('noLimit') : number(data.ports[key].unleased) }}</small>
        </div>
        <div><dt>{{ t('sources') }}</dt><dd>{{ number(data.udp_sources) }}</dd></div>
        <div><dt>{{ t('dropped') }} / {{ t('expired') }}</dt><dd>{{ number(data.udp_drops) }} / {{ number(data.udp_expired) }}</dd></div>
      </dl>
    </article>
  </div>
  <CertificateStatus v-if="data.certificate_periods?.length" :periods="data.certificate_periods"
                     :sampled-at="data.sampled_at_unix_ms"/>
  <article v-if="data.plugins?.items.length" class="panel">
    <header><h2>{{ t('plugins') }}</h2>
      <span class="muted">{{ t('pendingClose') }} {{ data.plugins.pending_close }} / {{ data.plugins.dropped_close }}</span>
    </header>
    <div class="scroll"><table>
      <thead><tr><th>{{ t('colName') }}</th><th>{{ t('action') }}</th><th>{{ t('active') }}</th>
        <th>{{ t('calls') }}</th><th>{{ t('modified') }}</th><th>{{ t('rejected') }}</th><th>{{ t('timeout') }}</th>
        <th>{{ t('latency') }}</th>
        <th>{{ t('busy') }}</th><th>{{ t('last') }}</th></tr></thead>
      <tbody><tr v-for="p in data.plugins.items" :key="p.index+'-'+p.op">
        <td>{{ p.name }}</td><td>{{ p.op }}</td><td>{{ p.active }}</td>
        <td>{{ p.ok }} / {{ p.failed }}</td><td>{{ p.modified }}</td><td>{{ p.rejected }}</td><td>{{ p.timed_out }}</td>
        <td>{{ p.last_ms == null ? '—' : p.last_ms+' ms' }}</td>
        <td>{{ p.busy }} / {{ p.cancelled }}</td><td>{{ p.last_problem || '—' }} {{ p.last_http_status }}</td>
      </tr></tbody>
    </table></div>
    <footer v-if="data.plugins.next_after">rfrps pl --after {{ data.plugins.next_after }}</footer>
  </article>
</template>
