<script setup lang="ts">
import { computed, onBeforeUnmount, ref } from "vue";

interface InstallMethod {
  id: string;
  label: string;
  command: string;
}

const methods: InstallMethod[] = [
  { id: "mise", label: "mise", command: "mise use -g jdix" },
  { id: "curl", label: "Shell", command: "curl -fsSL https://jdix.jdx.dev/install.sh | sh" },
  { id: "cargo", label: "Cargo", command: "cargo install jdix" },
  { id: "brew", label: "Homebrew", command: "brew install jdx/tap/jdix" },
];

const selected = ref("mise");
const status = ref("");
let copyTimer: number | undefined;
let copyGeneration = 0;

function clearCopyTimer() {
  if (copyTimer !== undefined) {
    window.clearTimeout(copyTimer);
    copyTimer = undefined;
  }
}

function selectMethod(id: string) {
  copyGeneration++;
  clearCopyTimer();
  selected.value = id;
  status.value = "";
}

onBeforeUnmount(() => {
  copyGeneration++;
  clearCopyTimer();
});

const current = computed(
  () => methods.find((m) => m.id === selected.value) ?? methods[0],
);

async function copyCommand() {
  const gen = ++copyGeneration;
  clearCopyTimer();
  try {
    await navigator.clipboard.writeText(current.value.command);
    if (gen !== copyGeneration) return;
    clearCopyTimer();
    status.value = "Copied";
    copyTimer = window.setTimeout(() => {
      if (gen === copyGeneration) {
        status.value = "";
      }
      copyTimer = undefined;
    }, 2000);
  } catch {
    if (gen !== copyGeneration) return;
    clearCopyTimer();
    status.value = "Select the command to copy it.";
  }
}
</script>

<template>
  <section class="JdixQuickStart" aria-label="Install jdix">
    <div class="method-tabs" role="group" aria-label="Installation method">
      <button
        v-for="method in methods"
        :key="method.id"
        type="button"
        :aria-pressed="selected === method.id"
        @click="selectMethod(method.id)"
      >
        {{ method.label }}
      </button>
    </div>
    <div class="install-command">
      <span class="prompt" aria-hidden="true">$</span>
      <code>{{ current.command }}</code>
      <button
        type="button"
        class="copy-btn"
        :aria-label="`Copy ${current.label} installation command`"
        @click="copyCommand"
      >
        {{ status === "Copied" ? "Copied" : "Copy" }}
      </button>
    </div>
    <p class="copy-status" role="status" aria-live="polite">{{ status }}</p>
    <p class="install-note">
      <span>Linux (x86_64 &amp; aarch64) · macOS (Apple Silicon &amp; Intel) · MIT License</span>
      <a href="/installation"
        >All install options <span aria-hidden="true">→</span></a
      >
    </p>
  </section>
</template>

<style scoped>
.JdixQuickStart {
  margin-top: 28px;
  max-width: 580px;
}
.method-tabs {
  display: inline-flex;
  gap: 4px;
  margin-bottom: 8px;
}
.method-tabs button {
  background: transparent;
  border: 1px solid transparent;
  border-radius: 6px;
  color: var(--vp-c-text-2);
  cursor: pointer;
  font-size: 12px;
  font-weight: 500;
  padding: 4px 10px;
  transition: color 0.15s, background 0.15s, border-color 0.15s;
}
.method-tabs button[aria-pressed="true"] {
  background: var(--vp-c-brand-soft);
  border-color: var(--vp-c-divider);
  color: var(--vp-c-brand-1);
}
.method-tabs button:hover {
  color: var(--vp-c-text-1);
}
.install-command {
  align-items: center;
  background: var(--vp-code-block-bg);
  border: 1px solid var(--vp-c-divider);
  border-radius: 9px;
  display: flex;
  gap: 10px;
  padding: 8px 8px 8px 16px;
  text-align: left;
}
.prompt {
  color: var(--vp-c-brand-1);
  font-family: var(--vp-font-family-mono);
  font-size: 13px;
  user-select: none;
}
code {
  color: var(--vp-c-text-1);
  flex: 1;
  font-family: var(--vp-font-family-mono);
  font-size: 13px;
  line-height: 1.7;
  overflow-wrap: anywhere;
  user-select: all;
}
.copy-btn {
  background: var(--vp-c-bg-soft);
  border: 1px solid var(--vp-c-divider);
  border-radius: 6px;
  color: var(--vp-c-brand-1);
  cursor: pointer;
  flex-shrink: 0;
  font-size: 12px;
  font-weight: 500;
  min-height: 36px;
  padding: 0 12px;
  transition: border-color 0.15s, background 0.15s;
}
.copy-btn:hover {
  border-color: var(--vp-c-brand-1);
  background: var(--vp-c-brand-soft);
}
.copy-status {
  color: var(--vp-c-brand-1);
  font-size: 12px;
  margin: 6px 0 0;
  min-height: 18px;
  text-align: left;
}
.install-note {
  color: var(--vp-c-text-2);
  display: flex;
  flex-wrap: wrap;
  font-size: 12px;
  gap: 8px 20px;
  justify-content: space-between;
  line-height: 1.6;
  margin-top: 4px;
}
a {
  color: var(--vp-c-brand-1);
  font-weight: 500;
}
a:hover {
  text-decoration: underline;
}
@media (max-width: 959px) {
  .JdixQuickStart {
    margin-left: auto;
    margin-right: auto;
  }
}
</style>
