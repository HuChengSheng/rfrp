<script setup lang="ts">
import {ref} from 'vue'
import Brand from './Brand.vue'
import GitHubLink from './GitHubLink.vue'
import Icon from './Icon.vue'
import LanguagePicker from './LanguagePicker.vue'
import {request, type Access} from './auth'
import {t, type Word} from './i18n'

defineProps<{ expired:boolean }>()
const emit=defineEmits<{authenticated:[value:Access]}>()
const key='rfrp.username'
const user=ref('admin')
const remember=ref(false)
try {
  const stored=localStorage.getItem(key)
  if(stored) { user.value=stored; remember.value=true }
} catch { /* Storage is optional. */ }
const password=ref('')
const visible=ref(false)
const busy=ref(false)
const error=ref<Word>()
const curves=Array.from({length:29},(_,i)=>{
  const f=i/28
  return { d:`M-30 ${470+f*230} C160 ${520+f*272},178 ${235+f*300},360 ${334+f*180} S566 ${658-f*240},835 ${438-f*240}`,
    opacity:.36+Math.sin(f*Math.PI)*.45, width:i%7===0?1.9:1.15 }
})
function preference() {
  if(!remember.value) {
    try { localStorage.removeItem(key) } catch { /* optional */ }
  }
}
async function login(){
  if(busy.value) return
  busy.value=true
  error.value=undefined
  try {
    const result=await request('login',{username:user.value,password:password.value})
    try {
      if (remember.value) localStorage.setItem(key,user.value)
      else localStorage.removeItem(key)
    } catch { /* Storage is optional. */ }
    emit('authenticated',result)
  } catch (e) {
    error.value=e===401?'badLogin':e===429?'slowLogin':e===403?'permissionHelp':'signInError'
  } finally {
    password.value=''
    visible.value=false
    busy.value=false
  }
}
</script>
<template>
  <main class="login">
    <div class="identity">
      <svg class="art" viewBox="0 0 750 790" preserveAspectRatio="xMidYMid slice" fill="none" aria-hidden="true"><defs>
        <linearGradient id="strand"><stop stop-color="#39cdba"/><stop offset=".45" stop-color="#80f0ce"/><stop offset=".77" stop-color="#26cab2"/><stop offset="1" stop-color="#278ed4"/></linearGradient>
        <pattern id="grid" patternUnits="userSpaceOnUse" width="25" height="25"><circle cx="1.4" cy="1.4" r=".95" fill="#a3efe0" fill-opacity=".25"/></pattern>
        <radialGradient id="halo"><stop stop-color="#9effdf" stop-opacity=".65"/><stop offset="1" stop-color="#4dffec" stop-opacity="0"/></radialGradient>
        </defs>
        <rect width="750" height="790" fill="url(#grid)" opacity=".6"/>
        <path v-for="line in curves" :key="line.d" :d="line.d" stroke="url(#strand)" :stroke-width="line.width" :opacity="line.opacity"/>
        <g stroke="#bcffea" stroke-width="1.8" stroke-dasharray="4 9" opacity=".8"><path d="M-30 677C170 722 177 426 350 420S584 527 795 234"/></g>
        <g v-for="point in ['158,577','351,420','572,408']" :key="point" :transform="'translate('+point+')'">
          <circle r="34" fill="url(#halo)"/><circle r="13" fill="#086e6a" stroke="#9ef3db"/><circle r="5.5" fill="#edfffb"/>
        </g>
      </svg>
      <Brand/>
      <div class="lead"><h2>{{t('console')}}</h2><p>{{t('consoleDescription')}}</p></div>
      <div class="byline">rfrps &nbsp;/&nbsp; Gateway Console</div>
    </div>
    <div class="entry">
      <div class="entry-bar"><Brand/><LanguagePicker/></div>
      <form @submit.prevent="login" method="post" :aria-busy="busy">
        <h1>{{t('signInTitle')}}</h1>
        <p class="intro">{{t('signInIntro')}}</p>
        <div v-if="error || expired" :role="error?'alert':'status'" class="notice" :class="{invalid:error}">
          <Icon :name="error?'warning':'info'"/>{{t(error || 'sessionExpired')}}
        </div>
        <label for="username">{{t('userLabel')}}</label>
        <div class="field"><Icon name="user"/>
          <input id="username" name="username" v-model="user" autocomplete="username" autocapitalize="none" spellcheck="false" :disabled="busy" required>
        </div>
        <label for="password">{{t('passLabel')}}</label>
        <div class="field"><Icon name="lock"/>
          <input id="password" name="password" v-model="password" :placeholder="t('passwordHint')" :type="visible?'text':'password'"
            autocomplete="current-password" :disabled="busy" required>
          <button type="button" class="reveal" :aria-label="t(visible?'hidePass':'showPass')" :aria-pressed="visible" @click="visible=!visible">
            <Icon :name="visible?'hide':'show'"/>
          </button>
        </div>
        <label class="choices"><input type="checkbox" v-model="remember" @change="preference">{{t('rememberName')}}</label>
        <button type="submit" class="submit" :disabled="busy">{{t(busy?'signingIn':'signIn')}}<Icon :name="busy?'refresh':'next'" :class="{spin:busy}"/></button>
      </form>
      <div class="credit"><span>rfrp &nbsp;·&nbsp; Gateway Console</span><GitHubLink/></div>
    </div>
  </main>
</template>
<style scoped>
.login{min-height:100svh;display:grid;grid-template-columns:49% 51%;background:white;color:#172b40;font-size:15px;line-height:1.6}
.identity{margin:16px;border-radius:22px;overflow:hidden;position:relative;background:radial-gradient(ellipse at 33% 61%,#116c6c,transparent 53%),radial-gradient(ellipse at 102% 67%,#084565,transparent 50%),linear-gradient(155deg,#09263a,#063e42 65%,#082b37);color:white;padding:clamp(32px,4.25vw,88px);display:flex;flex-direction:column}
.identity>*{position:relative}
.identity .art{width:100%;height:100%;position:absolute;inset:0}
.lead{margin-top:clamp(40px,9vh,120px)}
.lead h2{font-size:clamp(30px,3.2vw,58px);line-height:1.25;letter-spacing:-1px;font-weight:650}
.lead p{font-size:clamp(14px,1.25vw,19px);color:#cef1ec;margin-top:14px;max-width:31em}
.byline{display:flex;align-items:center;margin-top:auto;color:#bfdfdf;gap:12px;font:13px monospace;letter-spacing:1.3px}
.byline:before{content:"";width:28px;height:1px;background:#69d2bc}
.entry{position:relative;display:grid;grid-template-columns:minmax(0,1fr);place-items:center;padding:100px 38px 94px}
.entry .entry-bar{position:absolute;top:0;right:0}
.entry-bar .brand{display:none}
form{width:min(100%,380px)}
h1{font-size:31px;font-weight:700;line-height:1.36;letter-spacing:-.6px}
.intro{margin:9px 0 30px;color:#5c7287}
form>label{display:block;font-size:14px;font-weight:550;margin:19px 0 8px}
.field{display:flex;align-items:center;height:50px;padding:0 5px 0 15px;border-radius:10px;border:1px solid #cbd6df;gap:11px;color:#617991;box-shadow:0 1px 3px #00233806}
.field:focus-within{border-color:#087f72;box-shadow:0 0 0 3px #087f721c}
.field input:not([type=checkbox]){border:0;flex:1;min-width:0;height:44px;outline:none;color:#21364d;padding:0;font-size:16px}
.field .icon{width:20px;height:20px}
.field input::placeholder{color:#718298;font-size:14px}
button.reveal{border:0;background:none;padding:0;width:38px;height:38px}
form>label.choices,.submit,.notice{display:flex;align-items:center}
form>label.choices{width:fit-content;margin:10px 0 16px;gap:8px;min-height:36px;cursor:pointer;font-size:13px;font-weight:400;color:#475e73}
.choices input{margin:0;width:15px;height:15px}
.notice{padding:12px 15px;background:#eaf7f5;color:#095c54;font-size:14px;gap:8px;border-radius:9px;margin-bottom:16px}
.invalid{background:#fff1ef;color:#a23123}
button.submit{background:#087f72;color:white;justify-content:center;font-size:16px;font-weight:600;gap:10px;height:50px;width:100%;border-radius:10px;border:0;box-shadow:0 3px 7px #066e6014}
button.submit:hover:not(:disabled){background:#04695e;color:white}
.credit{color:#60748a;position:absolute;font-size:13px;bottom:24px;letter-spacing:.15px;display:flex;align-items:center;justify-content:center;flex-wrap:wrap;gap:0 14px;padding:0 12px}
.credit span{border-right:1px solid #d5dee5;padding-right:14px}
@media(max-width:760px){
  .login{display:block}
  .identity{display:none}
  .entry{padding:98px 26px 80px;min-height:100svh}
  .entry .entry-bar{width:100%;padding:0 26px}
  .entry-bar .brand{display:flex}
  .intro{font-size:14px;margin-bottom:26px}
  h1{font-size:27px}
  .credit{bottom:16px}
}
</style>
