<script setup lang="ts">
import Icon from './Icon.vue'
import { lang, languages, t } from './i18n'
</script>
<template>
  <div class="language">
    <Icon name="globe"/>
    <select id="language" v-model="lang" :aria-label="t('language')">
      <option v-for="(label,code) in languages" :key="code" :value="code">{{ label }}</option>
    </select>
  </div>
</template>
