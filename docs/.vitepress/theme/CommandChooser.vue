<script setup lang="ts">
import { ref } from "vue";

const choices = [
  ["run", "Launch an app"],
  ["x", "Pick an executable"],
  ["dev", "Use a dev shell"],
  ["build", "Get the files"],
];
const selected = ref("run");
</script>

<template>
  <div class="chooser">
    <fieldset>
      <legend>What do you want to do?</legend>
      <div class="choices">
        <label v-for="[command, goal] in choices" :key="command">
          <input v-model="selected" type="radio" name="goal" :value="command" />
          {{ goal }}
        </label>
      </div>
    </fieldset>
    <div aria-live="polite" aria-atomic="true">
      <div v-for="[command] in choices" v-show="selected === command" :key="command">
        <slot :name="command" />
      </div>
    </div>
  </div>
</template>

<style scoped>
.chooser {
  margin: 24px 0;
  padding: 20px;
  background: var(--vp-c-bg-soft);
  border: 1px solid var(--vp-c-divider);
  border-radius: 12px;
}
fieldset {
  padding: 0;
  border: 0;
  margin: 0;
  min-width: 0;
}
legend {
  font: 600 19px/1.4 var(--jdix-display);
  padding: 0;
  margin-bottom: 14px;
}
.choices {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(min(100%, 225px), 1fr));
  gap: 8px;
}
label {
  display: flex;
  align-items: center;
  gap: 10px;
  padding: 10px 12px;
  line-height: 1.5;
  font-weight: 500;
  font-size: 15px;
  cursor: pointer;
  background: var(--vp-c-bg);
  border: 1px solid var(--vp-c-divider);
  border-radius: 7px;
}
input { accent-color: var(--vp-c-brand-1); }
label:hover, label:has(:checked) { border-color: var(--vp-c-brand-1); }
label:has(:checked) {
  color: var(--vp-c-brand-1);
  background: var(--vp-c-brand-soft);
}
label:focus-within { outline: 2px solid var(--vp-c-brand-1); outline-offset: 2px; }
.chooser :deep(p:last-child) { margin-bottom: 0; }
.chooser :deep(div[class*="language-"]) {
  margin-inline: 0;
  border-radius: 7px;
  background-color: var(--vp-c-bg);
}
.chooser :deep(pre code) {
  white-space: pre-wrap;
  overflow-wrap: anywhere;
  min-width: 0;
  width: 100%;
}
.chooser :deep(p code) { white-space: nowrap; }
</style>
