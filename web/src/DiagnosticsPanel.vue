<script setup lang="ts">
import { computed } from 'vue'
import type { Row, Page } from './data'
import { groups, type Diagnostics } from './diagnostics'
import { t, number } from './i18n'
import Icon from './Icon.vue'

const props = defineProps<{row:Row; page:Page; diagnostics:Diagnostics}>()
const sections = computed(()=>groups(props.page,props.diagnostics,props.row))
</script>

<template>
  <details class="diagnostic" v-if="sections.length">
    <summary><Icon name="monitor"/>{{ t('backend') }}<Icon name="arrow"/></summary>
    <div class="details-grid">
      <section v-for="section in sections" :key="section.title" :data-section="section.title">
        <h3>{{ t(section.title) }}</h3>
        <dl>
          <div v-for="[key,value,warning] in section.fields" :key="key" :data-field="key">
            <dt>{{ t(key) }}</dt>
            <dd :class="{warn:warning}">{{ typeof value === 'number' ? number(value) : value }}</dd>
          </div>
        </dl>
        <p v-if="section.note">{{ t(section.note) }}</p>
      </section>
    </div>
  </details>
</template>
