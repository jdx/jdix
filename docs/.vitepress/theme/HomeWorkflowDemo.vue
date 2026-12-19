<script setup lang="ts">
import { computed, ref } from "vue";

interface Line {
  kind: "cmd" | "info" | "ok" | "dim";
  text: string;
}

interface Scenario {
  id: string;
  tab: string;
  eyebrow: string;
  title: string;
  copy: string;
  link: string;
  linkText: string;
  badge: string;
  lines: Line[];
}

const scenarios: Scenario[] = [
  {
    id: "flake",
    tab: "Flake project",
    eyebrow: "Native jdix CLI",
    title: "Clone any Nix flake and start working",
    copy: "Use an existing flake.nix and flake.lock directly — no Nix installation, no nix-daemon, no root, and no ./result clutter in your checkout. Prebuilt inputs come from cache.nixos.org with verified signatures; anything uncached builds in a local sandbox.",
    link: "/guides/flakes",
    linkText: "Explore flake workflows",
    badge: "rootless · ~/.local/share/jdix",
    lines: [
      { kind: "cmd", text: "git clone https://github.com/oxalica/nil && cd nil" },
      { kind: "cmd", text: "jdix dev -- cargo test" },
      { kind: "info", text: "evaluating flake.nix (exact .drv parity with Nix 2.36)" },
      { kind: "info", text: "substituting 42 signed paths from cache.nixos.org" },
      { kind: "ok", text: "dev shell ready in 0.24s (warm) · checkout clean" },
      { kind: "dim", text: "running 184 tests ... ok. 184 passed; 0 failed" },
    ],
  },
  {
    id: "symlink",
    tab: "Drop-in nix",
    eyebrow: "Strict Nix compat",
    title: "Run direnv, devenv, and CI scripts unchanged",
    copy: "Point an opt-in nix symlink at jdix (or run jdix nix <args...>). Tools that shell out to nix build, nix print-dev-env, nix flake metadata, and nix eval keep working verbatim with matching JSON output, exit codes, and nix.conf support.",
    link: "/guides/dev-shells",
    linkText: "Set up direnv & devenv",
    badge: "argv[0] = nix · jdix nix",
    lines: [
      { kind: "cmd", text: "nix --version" },
      { kind: "dim", text: "nix (Nix) 2.36.1" },
      { kind: "cmd", text: "direnv allow && cd ~/src/project" },
      { kind: "info", text: "direnv: loading .envrc (use flake)" },
      { kind: "info", text: "nix print-dev-env --json (cached activation hit)" },
      { kind: "ok", text: "direnv: export +CARGO_HOME +CC +PATH +PKG_CONFIG_PATH" },
    ],
  },
  {
    id: "mise",
    tab: "With mise",
    eyebrow: "Unified mise nix",
    title: "Mix flakes with mise tools, tasks, and libraries",
    copy: "mise embeds the same engine, store, and trust grants — no separate jdix install needed. Use mise nix <cmd> mirroring jdix 1:1, compose [flake] beneath mise.toml tools and tasks, or override ad hoc with --flake.",
    link: "/guides/mise-integration",
    linkText: "Read the mise integration guide",
    badge: "flake.lock + mise.lock",
    lines: [
      { kind: "cmd", text: "mise use nix:jq@1.8.2 && mise pkg add nix:zlib" },
      { kind: "ok", text: "locked nix:jq and [packages] zlib in mise.lock (signed catalog)" },
      { kind: "cmd", text: "mise run --flake .#ci test" },
      { kind: "info", text: "layering explicit --flake .#ci above mise.toml" },
      { kind: "ok", text: "ran task test in 0.19s · zero cross-task leakage" },
    ],
  },
  {
    id: "store",
    tab: "Opt-in /nix/store",
    eyebrow: "Native speed",
    title: "Zero relocation when you want maximum speed",
    copy: "Rootless relocation works everywhere with zero privileges. When you want binaries to execute verbatim at their original /nix/store paths with zero rewriting or Mach-O re-signing, opt into a single-user store — including FileVault-encrypted APFS volumes on macOS.",
    link: "/guides/system-store",
    linkText: "Compare rootless vs /nix/store",
    badge: "single-user · no daemon",
    lines: [
      { kind: "cmd", text: "jdix store setup" },
      { kind: "info", text: "FileVault active: creating encrypted APFS volume at /nix" },
      { kind: "info", text: "storing passphrase in System.keychain + boot unlock LaunchDaemon" },
      { kind: "ok", text: "/nix/store ready for user jdx (mode 0700, no daemon)" },
      { kind: "cmd", text: "jdix dev -- true" },
      { kind: "ok", text: "0.08s · verbatim /nix/store paths, zero relocation" },
    ],
  },
];

const active = ref("flake");
const scenario = computed(
  () => scenarios.find((s) => s.id === active.value) ?? scenarios[0],
);
</script>

<template>
  <section class="JdixDemo home-section" aria-labelledby="demo-title">
    <div class="demo-copy">
      <p class="home-eyebrow">{{ scenario.eyebrow }}</p>
      <h2 id="demo-title">{{ scenario.title }}</h2>
      <p class="copy-body">{{ scenario.copy }}</p>
      <a class="home-text-link" :href="scenario.link">
        {{ scenario.linkText }} <span aria-hidden="true">→</span>
      </a>
    </div>
    <div class="terminal">
      <div class="titlebar">
        <span class="terminal-dots" aria-hidden="true">● ● ●</span>
        <span>jdix workflow</span>
        <span class="demo-badge">{{ scenario.badge }}</span>
      </div>
      <div class="scenario-tabs" role="group" aria-label="Workflow examples">
        <button
          v-for="item in scenarios"
          :key="item.id"
          type="button"
          :aria-pressed="active === item.id"
          @click="active = item.id"
        >
          {{ item.tab }}
        </button>
      </div>
      <div class="screen" role="region" aria-live="polite" aria-label="Workflow terminal preview">
        <div
          v-for="(line, i) in scenario.lines"
          :key="`${scenario.id}-${i}`"
          class="term-line"
          :class="`line-${line.kind}`"
        >
          <span v-if="line.kind === 'cmd'" class="term-prompt">$</span>
          <span v-else-if="line.kind === 'ok'" class="term-check">✓</span>
          <span v-else-if="line.kind === 'info'" class="term-bullet">›</span>
          <span>{{ line.text }}</span>
        </div>
      </div>
    </div>
  </section>
</template>

<style scoped>
.JdixDemo {
  align-items: center;
  display: grid;
  gap: 48px;
  grid-template-columns: minmax(0, 0.88fr) minmax(0, 1.12fr);
  padding-bottom: 64px;
  padding-top: 48px;
}
.copy-body {
  color: var(--vp-c-text-2);
  font-size: 16px;
  line-height: 1.75;
  margin: 16px 0 22px;
  max-width: 440px;
}
.terminal {
  background: #0c1017;
  border: 1px solid #243044;
  border-radius: 12px;
  box-shadow: 0 20px 50px -24px rgba(0, 0, 0, 0.65);
  color: #e6eef8;
  min-width: 0;
  overflow: hidden;
}
.titlebar {
  align-items: center;
  background: #111723;
  border-bottom: 1px solid #222d40;
  color: #8ea1bc;
  display: flex;
  flex-wrap: wrap;
  font-family: var(--vp-font-family-mono);
  font-size: 11px;
  gap: 10px;
  padding: 12px 16px;
}
.terminal-dots {
  color: #465874;
  letter-spacing: 2px;
}
.demo-badge {
  color: #8de2d5;
  margin-left: auto;
}
.scenario-tabs {
  border-bottom: 1px solid #1c2536;
  display: flex;
  flex-wrap: wrap;
  gap: 4px;
  padding: 10px 14px;
}
.scenario-tabs button {
  background: transparent;
  border: 1px solid transparent;
  border-radius: 6px;
  color: #93a6c2;
  cursor: pointer;
  font-size: 12px;
  font-weight: 500;
  min-height: 34px;
  padding: 6px 11px;
  transition: color 0.15s, background 0.15s, border-color 0.15s;
}
.scenario-tabs button[aria-pressed="true"] {
  background: rgba(88, 180, 255, 0.14);
  border-color: rgba(88, 180, 255, 0.35);
  color: #7cc6ff;
}
.scenario-tabs button:hover {
  color: #edf3fb;
}
.screen {
  font-family: var(--vp-font-family-mono);
  font-size: 12.5px;
  line-height: 1.85;
  min-height: 210px;
  padding: 18px 20px 22px;
}
.term-line {
  display: flex;
  gap: 10px;
  word-break: break-word;
}
.line-cmd {
  color: #f3f7fd;
  font-weight: 500;
  margin-top: 4px;
}
.line-cmd:first-child {
  margin-top: 0;
}
.term-prompt {
  color: #58b4ff;
  user-select: none;
}
.line-info {
  color: #9db2ce;
}
.term-bullet {
  color: #5d7393;
  user-select: none;
}
.line-ok {
  color: #8de2d5;
}
.term-check {
  color: #63d9c5;
  user-select: none;
}
.line-dim {
  color: #798ca9;
  padding-left: 18px;
}
@media (max-width: 959px) {
  .JdixDemo {
    gap: 28px;
    grid-template-columns: 1fr;
    padding-top: 32px;
  }
}
</style>
