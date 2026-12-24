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
let pending: AbortController | undefined
let timer = 0
async function check(refresh=false) {
  if (pending || document.hidden) return
  clearTimeout(timer)
  const controller = new AbortController()
  pending = controller
  const timeout = window.setTimeout(()=>controller.abort(), 10000)
  let delay = 5 * 60_000
  state.value='checking'
  latest.value=undefined
  try {
    const headers = new Headers({'X-Rfrp-Console':'1'})
    if (refresh) headers.set('X-Rfrp-Check-Release','1')
    const response=await fetch('/console/api/release',{signal:controller.signal,cache:'no-store',redirect:'error',
      headers})
    if (!response.ok) throw response.status
    const result = await response.json()
    if (typeof result.latest==='string' && /^\d+\.\d+\.\d+$/.test(result.latest)) {
      latest.value=result.latest
    }
    state.value=latest.value && (result.state==='current'||result.state==='update') ? result.state : 'unknown'
    if (Number.isSafeInteger(result.check_in_ms)) delay=Math.max(1000, result.check_in_ms)
  } catch { state.value='unknown' }
  finally {
    clearTimeout(timeout)
    if (pending===controller) {
      pending=undefined
      if (!document.hidden) timer=window.setTimeout(()=>check(),delay)
    }
  }
}
function visibility() {
  if (document.hidden) clearTimeout(timer)
  else void check()
}
function close(e?:Event) {
  if (menu.value && !(e?.target instanceof Node && menu.value.contains(e.target))) menu.value.open=false
}
onMounted(()=>{
  document.addEventListener('pointerdown',close)
  document.addEventListener('visibilitychange',visibility)
  void check()
})
onUnmounted(()=>{
  clearTimeout(timer)
  pending?.abort()
  pending=undefined
  document.removeEventListener('pointerdown',close)
  document.removeEventListener('visibilitychange',visibility)
})
</script>
<template>
  <details class="version" ref="menu" @keydown.esc.stop="close()" @focusout="e=>{if(!menu?.contains(e.relatedTarget as Node|null)) close()}">
    <summary :class="state" :title="message" :aria-label="'rfrps v'+version+' · '+message">
      <Icon name="server"/><span>rfrps <strong>v{{ version }}</strong></span><Icon name="arrow"/>
    </summary>
    <div class="release-panel">
      <b role="status">{{ message }}</b>
      <span>{{ t('currentVersion') }} <strong>v{{ version }}</strong></span>
      <span>
        <span class="latest-label">{{ t('latestVersion') }}
          <button type="button" class="icon-btn" :aria-disabled="state==='checking'"
                  :title="t('refresh')" :aria-label="t('refresh')+' · '+t('latestVersion')" @click="check(true)">
            <Icon name="refresh" :class="{spin:state==='checking'}"/>
          </button>
        </span>
        <strong>{{ latest?'v'+latest:'—' }}</strong>
      </span>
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
.release-panel > span{color:var(--muted);display:flex;align-items:center;flex-wrap:wrap;justify-content:space-between;gap:4px;font-size:12px;font-weight:400}
.latest-label{display:inline-flex;align-items:center;gap:2px}
.icon-btn{width:26px;height:26px;margin:-4px 0;border:0;background:transparent;color:var(--green)}
.icon-btn[aria-disabled=true]{cursor:wait}
.icon-btn .icon{width:15px;height:15px}
strong{font-variant-numeric:tabular-nums}
a{background:#f2f6fa;justify-content:center;font-size:12px}
a:hover{background:#e8f4f1}
</style>
