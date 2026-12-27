import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { defineConfig } from "vitepress";
import { tabsMarkdownPlugin } from "vitepress-plugin-tabs";
import spec from "../cli/commands.json";
import { writeLlmsFiles } from "./llms.mjs";
import { socialCard, writeSocialCard } from "./social-images.mjs";

interface Cmd {
  full_cmd: string[];
  subcommands: Record<string, Cmd>;
  hide?: boolean;
}

function getCommands(cmd: Cmd): string[][] {
  const commands: string[][] = [];
  for (const sub of Object.values(cmd.subcommands)) {
    if (sub.hide) continue;
    commands.push(sub.full_cmd);
    commands.push(...getCommands(sub));
  }
  return commands;
}

const cliCommands = getCommands(spec.cmd);

const configDir = dirname(fileURLToPath(import.meta.url));
const cargoToml = readFileSync(resolve(configDir, "../../Cargo.toml"), "utf8");
const versionMatch = cargoToml.match(
  /\[workspace\.package\][\s\S]*?^\s*version\s*=\s*"([^"]+)"/m,
);
const latestVersion = versionMatch?.[1] ?? "0.0.0";
const siteUrl = "https://jdix.jdx.dev";
const siteDescription =
  "Run tools from nixpkgs, enter development shells and build flakes on Linux and macOS without installing Nix.";

export default defineConfig({
  title: "jdix",
  description: siteDescription,
  lang: "en-US",
  lastUpdated: true,
  srcExclude: ["design/**"],
  // Dark by default while still letting readers toggle light mode.
  appearance: "dark",
  cleanUrls: true,
  sitemap: {
    hostname: siteUrl,
  },
  markdown: {
    config(md) {
      md.use(tabsMarkdownPlugin);
    },
  },
  buildEnd(siteConfig) {
    writeLlmsFiles(siteConfig.srcDir, siteConfig.outDir, siteUrl);
  },
  themeConfig: {
    logo: "/logo.svg",
    nav: [
      {
        text: "Guides",
        link: "/getting-started",
        activeMatch: "^/(getting-started|installation|why-jdix|guides/)",
      },
      { text: "CLI", link: "/cli/", activeMatch: "^/cli/" },
      {
        text: "Reference",
        items: [
          { text: "Configuration", link: "/reference/configuration" },
          { text: "Rust libraries", link: "/reference/rust-api" },
          { text: "How jdix works", link: "/architecture/how-it-works" },
          { text: "Security and trust", link: "/architecture/security" },
          { text: "Nix compatibility tests", link: "/architecture/parity" },
          { text: "Binary relocation", link: "/reference/relocation" },
          { text: "FAQ", link: "/faq" },
        ],
      },
      {
        text: `v${latestVersion}`,
        link: "https://github.com/jdx/jdix/releases",
      },
    ],
    sidebar: [
      {
        text: "Start here",
        items: [
          { text: "Getting started", link: "/getting-started" },
          { text: "Your first flake", link: "/guides/first-flake" },
          { text: "Installation", link: "/installation" },
          { text: "Why jdix?", link: "/why-jdix" },
        ],
      },
      {
        text: "Work with a project",
        items: [
          { text: "Packages, apps and checks", link: "/guides/flakes" },
          { text: "Dev shells and direnv", link: "/guides/dev-shells" },
          { text: "Use flakes with mise", link: "/guides/mise-integration" },
          { text: "Migrate from Nix", link: "/guides/nix-compatibility" },
          { text: "Editors, MCP and completions", link: "/guides/editor-and-ai" },
        ],
      },
      {
        text: "Manage your environment",
        items: [
          { text: "Security and trust", link: "/architecture/security" },
          { text: "Choose a store", link: "/guides/system-store" },
          { text: "Caches and catalog", link: "/guides/caches-and-catalog" },
          { text: "CI and offline use", link: "/guides/ci-and-offline" },
          { text: "Troubleshooting", link: "/guides/troubleshooting" },
          { text: "FAQ", link: "/faq" },
        ],
      },
      {
        text: "Reference",
        items: [
          {
            text: "CLI reference",
            link: "/cli/",
            collapsed: true,
            items: [
              { text: "Settings", link: "/cli/configuration" },
              ...cliCommands.map((cmd) => ({
                text: cmd.join(" "),
                link: `/cli/${cmd.join("/")}`,
              })),
            ],
          },
          { text: "Configuration", link: "/reference/configuration" },
          { text: "Binary relocation", link: "/reference/relocation" },
          { text: "Rust libraries", link: "/reference/rust-api" },
          { text: "How jdix works", link: "/architecture/how-it-works" },
          { text: "Nix compatibility tests", link: "/architecture/parity" },
        ],
      },
    ],
    outline: { level: [2, 3] },
    socialLinks: [
      { icon: "github", link: "https://github.com/jdx/jdix" },
      { icon: "discord", link: "https://discord.gg/UBa7pJUN7Z" },
    ],
    editLink: {
      pattern: "https://github.com/jdx/jdix/edit/main/docs/:path",
      text: "Edit this page on GitHub",
    },
    search: { provider: "local" },
    footer: false,
  },
  head: [
    [
      "script",
      {},
      `(function () {
  try {
    var d = document.documentElement;
    var c = JSON.parse(localStorage.getItem("jdx-banner-cache") || "null");
    var expires = c && c.expires ? Date.parse(c.expires) : NaN;
    var now = Date.now();
    var metadataValid =
      c &&
      typeof c.id === "string" &&
      typeof c.height === "string" &&
      /^[1-9]\\d*(?:\\.\\d+)?px$/.test(c.height) &&
      Number.isFinite(c.width) &&
      typeof c.fontSize === "string" &&
      Number.isFinite(c.pixelRatio) &&
      Number.isFinite(c.cachedAt) &&
      c.cachedAt <= now &&
      now - c.cachedAt < 300000 &&
      (!c.expires || (typeof c.expires === "string" && Number.isFinite(expires) && now < expires));
    var contextMatches =
      metadataValid &&
      c.width === innerWidth &&
      c.fontSize === getComputedStyle(d).fontSize &&
      c.pixelRatio === devicePixelRatio;
    if (contextMatches && localStorage.getItem("jdx-banner-dismissed") !== c.id)
      d.style.setProperty("--vp-layout-top-height", c.height);
    else if (c && !metadataValid)
      localStorage.removeItem("jdx-banner-cache");
  } catch (e) {}
})();`,
    ],
    ["link", { rel: "icon", href: "/favicon.svg", type: "image/svg+xml" }],
    ["link", { rel: "manifest", href: "/site.webmanifest" }],
    ["meta", { name: "theme-color", content: "#0f131a" }],
    ["meta", { property: "og:site_name", content: "jdix" }],
    ["meta", { property: "og:locale", content: "en_US" }],
    ["meta", { name: "twitter:card", content: "summary_large_image" }],
    ["meta", { name: "twitter:site", content: "@jdxcode" }],
  ],
  transformHead({ pageData, title, description, siteConfig }) {
    const heading =
      pageData.relativePath === "index.md"
        ? "Nix without Nix."
        : pageData.title || "jdix";
    const card = socialCard(heading);
    writeSocialCard(siteConfig.outDir, card);
    const image = new URL(card.path, `${siteUrl}/`).toString();
    const imageAlt = `${heading} — jdix docs`;
    const url = new URL(
      pageData.relativePath.replace(/index\.md$/, "").replace(/\.md$/, ""),
      `${siteUrl}/`,
    ).toString();

    return [
      ["meta", { property: "og:type", content: "website" }],
      ["link", { rel: "canonical", href: url }],
      ["meta", { property: "og:url", content: url }],
      ["meta", { property: "og:image", content: image }],
      ["meta", { property: "og:image:width", content: "1200" }],
      ["meta", { property: "og:image:height", content: "630" }],
      ["meta", { property: "og:image:alt", content: imageAlt }],
      ["meta", { name: "twitter:image", content: image }],
      ["meta", { name: "twitter:image:alt", content: imageAlt }],
      ["meta", { property: "og:title", content: title }],
      ["meta", { property: "og:description", content: description }],
      ["meta", { name: "twitter:title", content: title }],
      ["meta", { name: "twitter:description", content: description }],
      [
        "script",
        { type: "application/ld+json" },
        JSON.stringify({
          "@context": "https://schema.org",
          "@type": "WebPage",
          name: title,
          description,
          url,
          isPartOf: { "@type": "WebSite", name: "jdix", url: siteUrl },
        }),
      ],
    ];
  },
});
