<template>
  <section class="JdixCompare home-section" aria-labelledby="compare-title">
    <div class="compare-header">
      <p class="home-eyebrow">Built for developer machines</p>
      <h2 id="compare-title">How jdix compares</h2>
      <p class="compare-sub">
        Same flake language, same derivations, and the same signed binary caches
        — without the operational weight of a system-wide Nix daemon.
      </p>
    </div>
    <div class="table-wrap">
      <table>
        <thead>
          <tr>
            <th>Capability</th>
            <th>jdix (rootless default)</th>
            <th>jdix (opt-in <code>/nix/store</code>)</th>
            <th>Upstream Nix</th>
          </tr>
        </thead>
        <tbody>
          <tr>
            <td>Root or daemon required</td>
            <td class="good">None</td>
            <td>One-time setup, no daemon</td>
            <td>Root installer + <code>nix-daemon</code></td>
          </tr>
          <tr>
            <td>Creates <code>/nix</code></td>
            <td class="good">No (lives under <code>$HOME</code>)</td>
            <td>Single-user, FileVault-aware</td>
            <td>Required (multi-user volume)</td>
          </tr>
          <tr>
            <td>Upstream <code>.drv</code> &amp; cache parity</td>
            <td class="good">Exact <code>.drv</code> match + <code>cache.nixos.org</code></td>
            <td class="good">Exact <code>.drv</code> match + verbatim store</td>
            <td>Reference implementation</td>
          </tr>
          <tr>
            <td>Binary relocation / macOS signing</td>
            <td>Automatic, in-place Mach-O signing</td>
            <td class="good">None (verbatim store paths)</td>
            <td>None</td>
          </tr>
          <tr>
            <td>Sandboxed local builds</td>
            <td class="good">Bubblewrap (Linux) · Seatbelt (macOS)</td>
            <td class="good">Bubblewrap (Linux) · Seatbelt (macOS)</td>
            <td>Linux sandbox · macOS relaxed by default</td>
          </tr>
          <tr>
            <td>Native <code>mise</code> integration</td>
            <td class="good">Built-in (flakes, tools, <code>[packages]</code>)</td>
            <td class="good">Built-in (shared store)</td>
            <td>External tool</td>
          </tr>
          <tr>
            <td>License &amp; implementation</td>
            <td class="good">Clean-room MIT Rust (zero <code>unsafe</code>)</td>
            <td class="good">Clean-room MIT Rust (zero <code>unsafe</code>)</td>
            <td>LGPL-2.1 C++</td>
          </tr>
        </tbody>
      </table>
    </div>
    <p class="compare-footer">
      <a class="home-text-link" href="/why-jdix">
        Read the full comparison and design rationale <span aria-hidden="true">→</span>
      </a>
    </p>
  </section>
</template>

<style scoped>
.JdixCompare {
  padding-bottom: 72px;
  padding-top: 64px;
}
.compare-header {
  max-width: 660px;
}
.compare-sub {
  color: var(--vp-c-text-2);
  font-size: 16px;
  line-height: 1.75;
  margin: 14px 0 28px;
}
.table-wrap {
  border: 1px solid var(--vp-c-divider);
  border-radius: 12px;
  overflow-x: auto;
}
table {
  border-collapse: collapse;
  font-size: 14px;
  margin: 0;
  width: 100%;
}
th,
td {
  border-bottom: 1px solid var(--vp-c-divider);
  padding: 13px 16px;
  text-align: left;
  vertical-align: top;
}
tr:last-child td {
  border-bottom: none;
}
th {
  background: var(--vp-c-bg-soft);
  color: var(--vp-c-text-1);
  font-family: var(--jdix-display);
  font-size: 13px;
  font-weight: 600;
  white-space: nowrap;
}
td {
  color: var(--vp-c-text-2);
}
td:first-child {
  color: var(--vp-c-text-1);
  font-weight: 500;
  white-space: nowrap;
}
td.good {
  color: var(--vp-c-text-1);
}
code {
  background: var(--vp-c-bg-soft);
  border-radius: 4px;
  font-family: var(--vp-font-family-mono);
  font-size: 12px;
  padding: 2px 5px;
}
.compare-footer {
  margin-top: 20px;
}
</style>
