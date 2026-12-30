<script setup lang="ts">
// A drawing of diagrams/build.mjs as part of the page: its text is text, and it follows the light or
// dark mode of the site, where the file alone follows the system.
const props = defineProps<{ svg: string; alt: string }>();
const art = decodeURIComponent(props.svg).replace(/@media \(prefers-color-scheme:dark\)\{(.*?\})\}/, ".dark $1");
</script>

<template>
  <!-- a span: markdown puts images into a paragraph, where a div is not allowed -->
  <span class="diagram" role="img" :aria-label="alt" tabindex="0" v-html="art" />
</template>

<style scoped>
.diagram {
  display: block;
  margin: 24px auto;
  max-width: 704px;
  overflow-x: auto;
}

/* on a phone it scrolls to the side: smaller, nobody could read it */
.diagram :deep(svg) {
  display: block;
  width: 100%;
  min-width: 620px;
  height: auto;
}
</style>
