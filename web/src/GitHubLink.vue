<template>
  <a class="github-link" href="https://github.com/HuChengSheng/rfrp" target="_blank" rel="noopener noreferrer"
     title="GitHub · HuChengSheng/rfrp">
    <img src="./github.svg" alt="GitHub" width="18" height="18">
    <slot><span aria-hidden="true">GitHub</span></slot>
  </a>
</template>

<style scoped>
.github-link{display:inline-flex;align-items:center;gap:7px;min-height:36px;border-radius:7px;font-weight:600}
.github-link img{display:block;object-fit:contain;flex:none}
.github-link:hover,.github-link:focus-visible{color:var(--green)}
</style>
