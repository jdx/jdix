<script setup lang="ts">
import { ref } from "vue";

const examples = [
  ["Run a tool", "jdix run nixpkgs#jq -- --version", "/getting-started"],
  ["Enter a dev shell", "jdix dev", "/guides/dev-shells"],
  ["Build a package", "jdix build .#hello", "/guides/first-flake"],
  ["Test with mise", "mise exec --flake -- cargo test", "/guides/mise-integration"],
];
const sections = [
  ["Coming from Nix?", "Compare commands and try the nix shim.", "/guides/nix-compatibility"],
  ["How it works", "Follow a package from the cache to your machine.", "/architecture/how-it-works"],
  ["Rust libraries", "Embed the same engine that powers mise.", "/reference/rust-api"],
];

const copied = ref("");
const error = ref("");
async function copy(command: string) {
  error.value = "";
  try {
    await navigator.clipboard.writeText(command);
    copied.value = command;
    setTimeout(() => {
      if (copied.value === command) copied.value = "";
    }, 1800);
  } catch {
    error.value = "Select the command to copy it manually.";
  }
}
</script>

<template>
  <main class="landing">
    <section class="intro">
      <div>
        <p class="label">jdix &nbsp; / &nbsp; Linux + macOS</p>
        <h1>Nix without<br /><span>Nix.</span></h1>
        <p class="summary">Run tools from nixpkgs, enter dev shells and build flakes. jdix is a single Rust binary that stores packages in your home directory. No daemon or root access required.</p>
        <div class="actions">
          <a href="/getting-started">Get started <span aria-hidden="true">→</span></a>
          <a href="/installation">Install jdix</a>
        </div>
      </div>
      <img src="/store.svg" alt="" width="520" height="420" />
    </section>
    <section>
      <h2>Pick a task</h2>
      <p class="hint">Try jq anywhere. For a project you trust, <a href="/getting-started#choose-a-command">choose a command →</a></p>
      <div v-for="[task, command, url] in examples" :key="url" class="example">
        <a :href="url">{{ task }} <span aria-hidden="true">→</span></a>
        <code>{{ command }}</code>
        <button :aria-label="'Copy ' + command" :title="copied === command ? 'Copied' : 'Copy command'" @click="copy(command)">
          <svg width="18" height="18" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.6" aria-hidden="true">
            <path v-if="copied === command" d="M3 10l5 5 9-10" />
            <g v-else><rect x="7" y="7" width="11" height="11" rx="2" /><path d="M4 13a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h7a2 2 0 0 1 2 2" /></g>
          </svg>
        </button>
      </div>
      <p role="status">{{ error }}<span class="sr-only">{{ copied && "Copied " + copied }}</span></p>
    </section>
    <nav aria-label="Explore jdix">
      <a v-for="[title, description, url] in sections" :key="url" :href="url">
        {{ title }} <span aria-hidden="true">→</span>
        <small>{{ description }}</small>
      </a>
    </nav>
  </main>
</template>

<style scoped>
.landing {
  margin: auto;
  width: min(1080px, 88%);
  padding: 48px 0 80px;
  --accent: var(--vp-c-brand-1);
}
.intro, .example, nav {
  display: grid;
  align-items: center;
}
.intro {
  grid-template-columns: 1fr 1fr;
  margin-bottom: 60px;
}
.intro img { width: 100%; height: auto; }
.label {
  font: 600 12px var(--vp-font-family-mono);
  text-transform: uppercase;
  letter-spacing: .12em;
  color: var(--accent);
}
h1, h2, a { font-family: var(--jdix-display); font-weight: 600; }
h1 {
  margin: 24px 0;
  font-size: clamp(56px, 7.4vw, 98px);
  line-height: .96;
  letter-spacing: -.065em;
}
span, button:hover, nav a:hover, .example a:hover { color: var(--accent); }
.summary, .hint, small { color: var(--vp-c-text-2); }
.summary { max-width: 470px; font-size: 18px; line-height: 1.65; }
.actions { display: flex; gap: 12px; margin-top: 30px; }
.actions a {
  padding: 11px 20px;
  border: 1px solid var(--vp-c-divider);
  border-radius: 8px;
}
.actions a:first-child {
  background: var(--accent);
  color: var(--vp-c-bg);
  border-color: transparent;
}
.actions span { color: inherit; margin-left: 10px; }
.actions a:hover { box-shadow: 0 0 0 4px var(--vp-c-brand-soft); }
h2 { font-size: 32px; line-height: 1.25; letter-spacing: -.04em; }
.hint a { color: var(--accent); text-decoration: underline; text-underline-offset: 3px; }
.hint { margin: 8px 0 22px; }
.example {
  grid-template-columns: 30% 1fr auto;
  border-top: 1px solid var(--vp-c-divider);
  padding: 10px 0;
}
.example a span { margin-left: 6px; }
code { font-size: 15px; overflow-wrap: anywhere; }
code::before { content: "$ "; color: var(--accent); }
button { color: var(--vp-c-text-2); padding: 12px; }
nav {
  align-items: start;
  border-top: 1px solid var(--vp-c-divider);
  padding-top: 56px;
  grid-template-columns: repeat(3, 1fr);
  gap: 32px;
  font-size: 21px;
}
small { display: block; margin-top: 8px; font: 16px/1.6 var(--vp-font-family-base); }
@media (max-width: 760px) {
  .intro, nav { grid-template-columns: 1fr; }
  .intro { margin-bottom: 24px; }
  .intro img { width: min(100%, 340px); margin: 8px auto 0; }
  h1 { font-size: min(14vw, 78px); }
  .actions a { padding: 10px 14px; }
  .example { grid-template-columns: 1fr auto; gap: 6px; padding: 16px 0; }
  .example a { grid-column: span 2; }
  code { font-size: 13px; }
}
</style>
