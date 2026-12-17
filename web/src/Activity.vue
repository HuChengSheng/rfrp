<script setup lang="ts">
import { computed, ref } from 'vue'
import { link, type Summary } from './data'
import Icon from './Icon.vue'
import { clock, t, number } from './i18n'
const props = defineProps<{ data: Summary }>()
const keys = ['clients','mappings','connections'] as const
const tone = ['#2878d4','#8062cc','#087f72']
const metric = ref(2)
const hover = ref<number>()
const rows = computed(()=>props.data.samples)
const top = computed(()=>Math.max(4, Math.ceil(Math.max(...rows.value.map(row=>row[metric.value+1]))/4)*4))
const span = computed(()=>Math.max(1, props.data.sampled_at_unix_ms - rows.value[0][0]))
const plot = computed(()=>rows.value.map(row=>({
  x:Math.max(0,Math.min(600,600*(row[0]-rows.value[0][0])/span.value)),
  y:164 - 164*row[metric.value+1]/top.value,
  count:row[metric.value+1], time:clock(row[0])
})))
const line = computed(()=>plot.value.map(p=>p.x+','+p.y).join(' '))
const point = computed(()=>plot.value[hover.value ?? -1] ?? plot.value.at(-1)!)
const slices = computed(()=>{
  let total = 0
  return Object.entries(props.data.by_type).filter(([,n])=>n.proxies>0).sort((a,b)=>b[1].proxies-a[1].proxies)
    .map(([key,stats],i)=>{
      const length = 100*stats.proxies/props.data.mappings
      const segment = {key, value:stats.proxies, length, offset:-total, color:
        ['#0d9484','#4c86e8','#8566cd','#ee9e4c','#d76382','#5db9cb','#60768e','#9cae58'][i]}
      total += length
      return segment
    })
})
function move(e:PointerEvent){
  const rect = (e.currentTarget as SVGSVGElement).getBoundingClientRect()
  const target = (e.clientX-rect.left)/rect.width*600
  hover.value = plot.value.reduce((best,p,i)=>Math.abs(p.x-target)<Math.abs(plot.value[best].x-target)?i:best,0)
}
</script>
<template>
  <article class="panel chart">
    <header><h2>{{ t('series') }}</h2>
      <div class="segments">
        <button type="button" v-for="(key,i) in keys" :key="key" :aria-pressed="metric===i" @click="metric=i">{{ t(key) }}</button>
      </div>
    </header>
    <div class="readout">
      <span class="point" :class="keys[metric]"></span>
      <b>{{ number(point.count) }}</b> {{ t(keys[metric]) }} <small>{{ point.time }}</small>
    </div>
    <div class="graph">
      <div class="axis"><span v-for="i in 5" :key="i">{{ number((5-i)*top/4) }}</span></div>
      <svg role="img" :aria-label="t(keys[metric]) + ' ' + point.count" viewBox="0 0 600 164" preserveAspectRatio="none"
        @pointermove="move" @pointerleave="hover=undefined">
        <defs>
          <linearGradient id="gradient" x1="0" y1="0" x2="0" y2="1">
            <stop :stop-color="tone[metric]" stop-opacity=".18"/><stop offset="1" :stop-color="tone[metric]" stop-opacity=".025"/>
          </linearGradient>
        </defs>
        <path v-for="i in 5" :key="i" :d="'M0 '+(i-1)*41+'h600'" stroke="#dce4e8" stroke-dasharray="3 4"/>
        <polygon v-if="plot.length>1" :points="'0,164 '+line+' '+plot.at(-1)!.x+',164'" fill="url(#gradient)"/>
        <polyline :points="line" :stroke="tone[metric]" stroke-width="2.6" stroke-linejoin="round" fill="none" vector-effect="non-scaling-stroke"/>
        <line :x1="point.x" y1="0" :x2="point.x" y2="164" :stroke="tone[metric]" stroke-dasharray="4 4" opacity=".55"/>
        <circle :cx="point.x" :cy="point.y" r="5" stroke="white" stroke-width="2" :fill="tone[metric]"/>
      </svg>
      <div class="times"><span>{{ plot[0].time }}</span><span v-if="plot.length>4">{{ plot[Math.floor(plot.length/2)].time }}</span><span>{{ t('now') }}</span></div>
    </div>
  </article>
  <article class="panel distribution">
    <header><h2>{{ t('mix') }}</h2><span class="muted">{{ t(data.live?'byType':'gateway') }}</span></header>
    <div class="donut-wrap">
      <div class="donut">
        <svg viewBox="0 0 112 112" role="img" :aria-label="t('total') + ' ' + data.mappings">
          <circle r="46" cx="56" cy="56" fill="none" stroke="#edf1f4" stroke-width="12"/>
          <circle v-for="s in slices" :key="s.key" r="46" cx="56" cy="56" transform="rotate(-90 56 56)"
            fill="none" stroke-width="12" :stroke="s.color" pathLength="100" :stroke-dashoffset="s.offset"
            :stroke-dasharray="Math.max(0.1, s.length - (slices.length===1 ? 0 : Math.min(.9,s.length*.1)))+' 100'"/>
        </svg>
        <div><strong>{{ number(data.mappings) }}</strong><small>{{ t('total') }}</small></div>
      </div>
      <div class="legend" v-if="slices.length">
        <component v-for="s in slices" :is="data.live?'a':'span'" :key="s.key" :data-type="s.key"
          :href="data.live?link('mappings',undefined,{type:s.key,instance:data.instance_id}):undefined">
          <svg width="9" height="9"><circle cx="4.5" cy="4.5" r="4.5" :fill="s.color"/></svg>
          {{ s.key.toUpperCase() }}<b>{{ number(s.value) }}</b><Icon v-if="data.live" name="arrow"/>
        </component>
      </div>
      <span v-else class="muted">{{ t('noMaps') }}</span>
    </div>
  </article>
</template>
