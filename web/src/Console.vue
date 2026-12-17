<script setup lang="ts">
import {ref, onUnmounted, watchEffect} from 'vue'
import App from './App.vue'
import Login from './Login.vue'
import Problem from './Problem.vue'
import Brand from './Brand.vue'
import LanguagePicker from './LanguagePicker.vue'
import { request, type Access } from './auth'
import { t } from './i18n'

const access = ref<Access>()
const expired = ref(false)
const problem = ref<403|404|503>()
const busy = ref(false)
const logoutError = ref(false)
const shell = ['/','/ui','/ui/','/console','/console/'].includes(location.pathname)
let expiry = 0
let generation = 0
const channel = typeof BroadcastChannel === 'function' ? new BroadcastChannel('rfrp.console') : null

function update(value:Access, timedOut=false) {
  generation++
  clearTimeout(expiry)
  access.value=value
  expired.value=timedOut
  logoutError.value=false
  problem.value=undefined
  busy.value=false
  if (value.mode==='session') {
    expiry=window.setTimeout(()=>update({mode:'login'},true),value.remainingMs)
  }
}

async function refresh() {
  if (!shell) { problem.value=404; return }
  const run = ++generation
  busy.value=true
  try {
    const next = await request('session')
    if (run === generation) update(next, access.value?.mode==='session' && next.mode==='login')
  } catch (e) {
    if (run === generation) problem.value = e===403 ? 403 : e===404 ? 404 : 503
  } finally { if (run === generation) busy.value=false }
}

function signedIn(value:Access) {
  update(value)
  channel?.postMessage('changed')
}

async function logout() {
  busy.value=true
  logoutError.value=false
  try {
    await request('logout')
    update({mode:'login'})
    channel?.postMessage('logout')
  } catch {
    logoutError.value=true
    busy.value=false
  }
}

if (channel) channel.onmessage=event=>{
  if (event.data==='logout') update({mode:'login'})
  else if (event.data==='changed') void refresh()
}
function restore(event:PageTransitionEvent) {
  if (event.persisted) { access.value=undefined; void refresh() }
}
window.addEventListener('pageshow', restore)
onUnmounted(()=>{
  generation++
  clearTimeout(expiry)
  window.removeEventListener('pageshow', restore)
  channel?.close()
})
watchEffect(()=>{
  if(problem.value) document.title=problem.value+' · rfrp'
  else if(access.value?.mode==='login') document.title=t('signInTitle')
})
void refresh()
</script>
<template>
  <div v-if="problem" class="standalone-error">
    <div class="entry-bar"><Brand/><LanguagePicker/></div>
    <main><Problem :code="problem" :busy="busy" @retry="refresh"/></main>
  </div>
  <Login v-else-if="access?.mode==='login'" :expired="expired" @authenticated="signedIn"/>
  <App v-else-if="access" :key="access.mode==='session'?access.username+access.role:'open'"
    :account="access.mode==='session'?access:undefined" :signing-out="busy" :logout-error="logoutError"
    @expired="update({mode:'login'},true)" @logout="logout"/>
  <div v-else class="entry-loading" role="status">{{t('loading')}}</div>
</template>
