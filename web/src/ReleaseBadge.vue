<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref } from 'vue'
import { t } from './i18n'
import Icon from './Icon.vue'
import github from './github.svg'

defineProps<{version:string}>()
const menu = ref<HTMLDetailsElement>()
const state = ref<'current'|'update'|'unknown'|'checking'>('checking')
const latest = ref<string>()
const url = computed(()=>'https://github.com/HuChengSheng/rfrp/releases'+(latest.value?'/tag/v'+latest.value:''))
const message = computed(()=>t(state.value==='current'?'upToDate':state.value==='update'?'updateReady':state.value==='checking'?'checkingVersion':'unknownVersion'))
const controller = new AbortController()
let nextCheck = 0
async function check() {
  if (Date.now()<nextCheck) return
  nextCheck=Date.now()+900000
  state.value='checking'
  latest.value=undefined
  try {
    const response=await fetch('/console/api/release',{signal:controller.signal,cache:'no-store',redirect:'error',
      headers:{'X-Rfrp-Console':'1'}})
    if (!response.ok) throw response.status
    const result = await response.json()
    if (typeof result.latest==='string' && /^\d+\.\d+\.\d+$/.test(result.latest)) {
      latest.value=result.latest
      nextCheck=Date.now()+21600000
    }
    state.value=latest.value && (result.state==='current'||result.state==='update') ? result.state : 'unknown'
  } catch { state.value='unknown' }
}
function close(e?:Event) {
  if (menu.value && !(e?.target instanceof Node && menu.value.contains(e.target))) menu.value.open=false
}
onMounted(()=>{document.addEventListener('pointerdown',close);void check()})
onUnmounted(()=>{controller.abort();document.removeEventListener('pointerdown',close)})
</script>
<template>
  <details class="version" ref="menu" @toggle="menu?.open && check()" @keydown.esc.stop="close()" @focusout="e=>{if(!menu?.contains(e.relatedTarget as Node|null)) close()}">
    <summary :class="state" :title="message" :aria-label="'rfrps v'+version+' · '+message">
      <Icon name="server"/><span>rfrps <strong>v{{ version }}</strong></span><Icon name="arrow"/>
    </summary>
    <div class="release-panel">
      <b>{{ message }}</b>
      <span>{{ t('currentVersion') }} <strong>v{{ version }}</strong></span>
      <span>{{ t('latestVersion') }} <strong>{{ latest?'v'+latest:'—' }}</strong></span>
      <a :href="url" target="_blank" rel="noopener noreferrer"><img :src="github" alt="GitHub" width="16" height="16">{{ t('viewRelease') }}</a>
    </div>
  </details>
</template>
<style scoped>
.version{width:100%;position:relative}
summary, a{display:flex;align-items:center;gap:8px;cursor:pointer;padding:11px;border-radius:9px}
summary{background:#f0f3f7;color:#4f6075;list-style:none}
summary::-webkit-details-marker{display:none}
.current{color:#087564;background:#e1f6ec}
.update{color:#885a06;background:#fff1c4}
summary .icon:last-child{margin-left:auto;width:13px;transform:rotate(-90deg)}
details[open] summary .icon:last-child{transform:rotate(90deg)}
.release-panel{position:absolute;bottom:calc(100% + 8px);left:0;right:0;padding:13px 11px;background:white;border:1px solid var(--line);border-radius:12px;box-shadow:0 5px 18px #1d35451c;display:grid;gap:9px;overflow-wrap:anywhere}
.release-panel span{color:var(--muted);display:flex;flex-wrap:wrap;justify-content:space-between;gap:4px;font-size:12px;font-weight:400}
strong{font-variant-numeric:tabular-nums}
a{background:#f2f6fa;justify-content:center;font-size:12px}
a:hover{background:#e8f4f1}
</style>
