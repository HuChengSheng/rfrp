<script setup lang="ts">
import { link, type PortRow } from './data'
import { t, number, bytes } from './i18n'
import Icon from './Icon.vue'
defineProps<{rows:PortRow[],instance:string}>()
</script>

<template>
  <p class="note">{{ t('trafficScope') }}</p>
  <p class="empty" v-if="!rows.length">{{ t('empty') }}</p>
  <div v-else class="scroll">
    <table class="port-usage">
      <thead><tr>
        <th>{{ t('port') }}</th><th>{{ t('type') }}</th>
        <th>{{ t('mappings') }}</th><th>{{ t('connections') }}</th>
        <th>{{ t('closedCount') }}</th><th>{{ t('up') }}</th>
        <th>{{ t('down') }}</th><th>{{ t('totalBytes') }}</th>
      </tr></thead>
      <tbody>
        <tr v-for="{port,type,traffic:stats} in rows" :key="port+'-'+type" :data-port="port">
          <td><strong class="port">{{ port }}</strong></td><td><span class="tag">{{ type.toUpperCase() }}</span></td>
          <td :data-label="t('mappings')"><a class="inline-link" :href="link('mappings',undefined,{port,type,instance})">{{ number(stats.mappings) }}</a></td>
          <td :data-label="t('connections')"><a class="inline-link" :href="link('connections',undefined,{port,type,instance})">{{ number(stats.active) }}</a></td>
          <td :data-label="t('closedCount')">{{ number(stats.completed) }}</td>
          <td :data-label="t('up')" :title="number(stats.up)+' B'"><Icon name="up"/>{{ bytes(stats.up) }}</td>
          <td :data-label="t('down')" :title="number(stats.down)+' B'"><Icon name="down"/>{{ bytes(stats.down) }}</td>
          <td :data-label="t('totalBytes')" :title="number(stats.up+stats.down)+' B'"><strong>{{ bytes(stats.up+stats.down) }}</strong></td>
        </tr>
      </tbody>
    </table>
  </div>
</template>
<style scoped>
.port-usage :is(td,th):nth-child(n+3){text-align:right;font-variant-numeric:tabular-nums}
.port-usage .icon{width:15px;height:15px;color:#0c927f;margin-right:4px}
.port-usage td:nth-child(7) .icon{color:#407acb}
@media(max-width:850px){
  .port-usage,.port-usage tbody{display:block}
  .port-usage thead{display:none}
  .port-usage tr{display:grid;grid-template-columns:repeat(2,minmax(0,1fr));gap:12px;border-top:1px solid var(--line);padding:16px}
  .port-usage tr td:nth-child(n){border:0;padding:0;text-align:left;white-space:normal;overflow-wrap:anywhere}
  .port-usage td[data-label]::before{display:block;color:var(--muted);font-size:12px;content:attr(data-label)}
}
</style>
