<script setup lang="ts">
import { computed } from 'vue'
import Icon from './Icon.vue'
import {t} from './i18n'
const props=defineProps<{code:403|404|503,busy:boolean,returnTo?:string}>()
defineEmits<{ retry:[] }>()
const title=computed(()=>t(props.code===404?'pageMissing':props.code===403?'noAccess':'unavailable'))
const detail=computed(()=>t(props.code===404?'missingHelp':props.code===403?'permissionHelp':'unavailableHelp'))
</script>
<template>
  <section role="alert" class="alert problem" :data-error="code">
    <div class="error-mark"><Icon :name="code===404?'search':code===403?'lock':'server'"/></div>
    <strong>{{ code }}</strong>
    <h1>{{title}}</h1>
    <p>{{detail}}</p>
    <div class="problem-actions">
      <button v-if="code===503" class="primary" :disabled="busy" @click="$emit('retry')"><Icon name="refresh" :class="{spin:busy}"/>{{ t('retryNow') }}</button>
      <a v-if="returnTo && returnTo!=='#/dashboard' && code===404" :href="returnTo">{{ t('back') }}</a>
      <a :href="returnTo && code!==503?'#/dashboard':'/#/dashboard'">{{ t('toDashboard') }}<Icon name="next"/></a>
    </div>
  </section>
</template>
<style scoped>
.problem{background:transparent;color:inherit;flex-direction:column;justify-content:center;text-align:center;min-height:calc(100svh - 96px);padding:28px 22px 64px;gap:12px}
.error-mark{border-radius:17px;background:#dff4ef;color:#067765;padding:14px;display:grid;margin-bottom:6px}
.error-mark .icon{width:31px;height:31px}
.problem strong{font:700 65px/1.1 system-ui;letter-spacing:-3px;color:#087f72}
.problem h1{font-size:clamp(22px,3vw,28px);line-height:1.35}
.problem p{font-size:15px;color:#53677c;max-width:430px}
.problem-actions{margin-top:14px;display:flex;align-items:center;justify-content:center;flex-wrap:wrap;gap:16px}
.problem-actions a,.problem-actions button{display:flex;align-items:center;gap:6px;height:42px;font-size:14px;font-weight:600}
.problem-actions a{color:var(--green)}
</style>
