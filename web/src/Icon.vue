<script setup lang="ts">
const paths = {
  user:'M16 8a4 4 0 1 1-8 0 4 4 0 1 1 8 0 M5 20c0-8 14-8 14 0',
  show:'M2 12Q12-3 22 12Q12 27 2 12Z M15 12a3 3 0 1 1-6 0 3 3 0 1 1 6 0',
  hide:'M3 3l18 18M9 5q6-2 13 7l-3 4M6 7l-4 5q7 9 14 6M10 10a3 3 0 0 0 4 4',
  info:'M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0M12 11v5m0-9v.4',
  exit:'M10 3H4v18h6M9 12h12m-5-5 5 5-5 5',
  warning:'M12 3 2 21h20L12 3M12 10v4m0 3v.2',
  dashboard:'M3 3h7v7H3z M14 3h7v7h-7z M3 14h7v7H3z M14 14h7v7h-7z',
  monitor:'M2 12h5l3-9 4 18 3-9h5',
  traffic:'M4 20V4m0 16h17M8 16v-5m5 5V5m5 11V8',
  clients:'M4 4h16a1 1 0 0 1 1 1v11H3V5a1 1 0 0 1 1-1 M12 16v4 M8 20h8',
  mappings:'M4 7h16l-4-4 M20 17H4l4 4 M7 4 4 7l3 3 M17 14l3 3-3 3',
  connections:'M9 15l6-6 M7 9 5 11a5 5 0 0 0 7 7l2-2 M10 8l2-2a5 5 0 0 1 7 7l-2 2',
  events:'M3 11a9 9 0 1 1 2 7 M3 4v7h6 M12 7v5l3 2',
  refresh:'M20 10a8 8 0 0 0-14-4L3 9 M3 4v5h5 M4 14a8 8 0 0 0 14 4l3-3 M21 20v-5h-5',
  globe:'M21 12a9 9 0 1 1-18 0 9 9 0 0 1 18 0 M3 12h18 M12 3q-8 9 0 18 8-9 0-18',
  clock:'M21 12a9 9 0 1 1-18 0 9 9 0 0 1 18 0 M12 7v5l4 2',
  server:'M3 4h18v6H3z M3 14h18v6H3z M6 7h1 M6 17h1',
  next:'M5 12h14 M14 6l6 6-6 6',
  arrow:'M9 5l7 7-7 7',
  search:'M17 10a7 7 0 1 1-14 0 7 7 0 0 1 14 0 M15 15l6 6',
  lock:'M5 10h14v11H5z M8 10V7a4 4 0 0 1 8 0v3 M12 14v3',
  menu:'M3 6h18 M3 12h18 M3 18h18',
  close:'M5 5l14 14 M5 19 19 5',
  up:'M12 21V3 M6 9l6-6 6 6',
  down:'M12 3v18 M6 15l6 6 6-6',
}
defineProps<{name:keyof typeof paths}>()
</script>
<template>
  <svg class="icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-linecap="round"
    stroke-linejoin="round" stroke-width="1.8" aria-hidden="true"><path :d="paths[name]"/></svg>
</template>
