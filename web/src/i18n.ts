import { ref, computed, watchEffect } from 'vue'
import simplified from './locales/zh-CN.json'
import traditional from './locales/zh-TW.json'
import english from './locales/en.json'
import japanese from './locales/ja.json'
import korean from './locales/ko.json'
import french from './locales/fr.json'
import german from './locales/de.json'
import spanish from './locales/es.json'

export const languages = {
  'zh-CN':'简体中文', 'zh-TW':'繁體中文', en:'English', ja:'日本語',
  ko:'한국어', fr:'Français', de:'Deutsch', es:'Español',
} as const
type Language = keyof typeof languages
export type Word = keyof typeof english
const words: Record<Language, Record<Word,string>> = {
  'zh-CN':simplified, 'zh-TW':traditional, en:english, ja:japanese,
  ko:korean, fr:french, de:german, es:spanish,
}
const key = 'rfrp.locale'
function supported(value:string|null):value is Language {
  return value !== null && Object.hasOwn(languages,value)
}
function detect():Language {
  // Only the primary preference participates. An unsupported first language
  // always falls back to English, even if a secondary language is available.
  const first = (navigator.languages?.[0] || navigator.language || 'en').replaceAll('_','-')
  try {
    const locale = new Intl.Locale(first)
    if (locale.language === 'zh') {
      const script = locale.maximize().script
      return script === 'Hant' ? 'zh-TW' : script === 'Hans' ? 'zh-CN' : 'en'
    }
    return supported(locale.language) ? locale.language : 'en'
  } catch { return 'en' }
}
const system = ref(detect())
window.addEventListener('languagechange', () => { system.value = detect() })
const preference = ref<Language>()
try {
  const saved = localStorage.getItem(key)
  if (supported(saved)) preference.value = saved
} catch { /* browsing without storage */ }
export const lang = computed<Language>({
  get: () => preference.value ?? system.value,
  set(value) {
    if (!supported(value)) return
    // Returning to the browser's current language restores automatic detection.
    preference.value = value === system.value ? undefined : value
    try {
      if (preference.value) localStorage.setItem(key, preference.value)
      else localStorage.removeItem(key)
    } catch { /* optional preference */ }
  }
})
watchEffect(() => { document.documentElement.lang = lang.value })
export const t = (id:Word) => words[lang.value][id]
export function workMode(row:{work_mode?:string,multiplex?:boolean}) {
  if (row.work_mode === 'mixed') return t('muxMixed')
  if (row.work_mode === 'independent' || row.multiplex === false) return t('muxDedicated')
  if (row.work_mode === 'multiplexed' || row.multiplex === true) return t('muxShared')
  return undefined
}
export function account(row:{user?:string|null,auth_method?:string}) {
  if (!row.auth_method) return row.user || undefined
  const method = row.auth_method==='mtls' ? 'mTLS' : row.auth_method==='oidc' ? 'OIDC' : 'Token'
  return (row.user || t('globalAccess')) + ' · ' + method
}
export function since(seconds:number) {
  return ['fr','de','es'].includes(lang.value) ? t('ago') + duration(seconds) : duration(seconds) + t('ago')
}
export const number = (n?:number|null) => n == null ? '—' : n.toLocaleString(lang.value)
export const date = (n?:number|null) => n ? new Date(n*1000).toLocaleString(lang.value, {
  month:'2-digit',day:'2-digit',hour:'2-digit',minute:'2-digit',second:'2-digit',hour12:false,
}) : '—'
export const clock = (n:number) => new Date(n).toLocaleTimeString(lang.value, {hour12:false})
export function duration(sec:number) {
  const values = [Math.floor(sec/86400),Math.floor(sec/3600)%24,Math.floor(sec/60)%60,Math.floor(sec)%60]
  const start = Math.max(0,values.findIndex(v=>v>0))
  if (sec < 1) return '0'+t('sec')
  const units = ['day','hour','min','sec'] as const
  return values.slice(start,start+2).map((v,i)=>v+t(units[start+i])).join(' ')
}
export function bytes(n?:number|null) {
  if (n == null) return '—'
  const i = n ? Math.min(4,Math.floor(Math.log(n)/Math.log(1024))) : 0
  return (n/1024**i).toLocaleString(lang.value, { maximumFractionDigits:1 }) + ' ' + ['B','KiB','MiB','GiB','TiB'][i]
}
