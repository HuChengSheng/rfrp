<script setup lang="ts">
import { computed } from 'vue'
import { type CertificatePeriod } from './data'
import { lang, t } from './i18n'
import Icon from './Icon.vue'

const props = defineProps<{ periods:CertificatePeriod[], sampledAt:number }>()
const roles = {transport:'certTransport',web:'certWeb',metrics:'certMetrics',vhost:'certVhost'} as const
const warningSeconds = 14 * 86400
function validity(cert:CertificatePeriod, now:number):'certUnknown'|'certFuture'|'certExpired'|'certSoon'|'certValid' {
  const start = cert.not_before_unix, end = cert.not_after_unix
  if (start == null || end == null) return 'certUnknown'
  if (now < start) return 'certFuture'
  if (now > end) return 'certExpired'
  return end-now <= warningSeconds ? 'certSoon' : 'certValid'
}
const dates = computed(() => new Intl.DateTimeFormat(lang.value, {
  year:'numeric',month:'short',day:'numeric',hour:'2-digit',minute:'2-digit',second:'2-digit',hourCycle:'h23'
}))
const rows = computed(() => props.periods.map(cert => ({
  role:cert.listener,
  state:validity(cert, Math.floor(props.sampledAt/1000)),
  end:cert.not_after_unix == null ? null : new Date(cert.not_after_unix*1000),
})))
</script>

<template>
  <article class="panel certificates">
    <header><h2><Icon name="lock"/>{{ t('certTitle') }}</h2><span class="muted">{{ t('certNote') }}</span></header>
    <ul>
      <li v-for="row in rows" :key="row.role" :data-listener="row.role" :data-validity="row.state">
        <strong>{{ t(roles[row.role]) }}</strong>
        <span class="pill" :class="row.state==='certValid'?'good':'warn'"><i/>{{ t(row.state) }}</span>
        <time v-if="row.end" :datetime="row.end.toISOString()" :title="row.end.toUTCString()">
          {{ t('expiring') }} · {{ dates.format(row.end) }}
        </time>
      </li>
    </ul>
  </article>
</template>

<style scoped>
.certificates ul{list-style:none;display:grid;grid-template-columns:repeat(auto-fit,minmax(min(100%,250px),1fr));padding:0 21px 20px;margin:0;gap:16px 22px}
.certificates li{display:flex;align-items:center;flex-wrap:wrap;gap:6px 10px;min-width:0}
.certificates strong{font-weight:600;overflow-wrap:anywhere}
.certificates time{flex-basis:100%}
.certificates [data-validity=certExpired] .pill,.certificates [data-validity=certFuture] .pill{color:#a52c2c;background:#fcebea}
.certificates [data-validity=certExpired] i,.certificates [data-validity=certFuture] i{background:currentColor}
@media(max-width:580px){.certificates ul{padding:0 15px 16px}}
</style>
