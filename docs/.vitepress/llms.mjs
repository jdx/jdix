import { readFileSync, readdirSync, writeFileSync } from "node:fs";
import { join, relative, resolve } from "node:path";

function walkMarkdown(dir) {
  const files = [];
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    if (
      entry.name.startsWith(".") ||
      entry.name === "node_modules" ||
      entry.name === "public" ||
      entry.name === "design"
    ) {
      continue;
    }
    const full = join(dir, entry.name);
    if (entry.isDirectory()) {
      files.push(...walkMarkdown(full));
    } else if (entry.name.endsWith(".md")) {
      files.push(full);
    }
  }
  return files.sort();
}

function parseFrontmatter(raw) {
  if (!raw.startsWith("---\n")) {
    return { meta: {}, body: raw };
  }
  const end = raw.indexOf("\n---\n", 4);
  if (end === -1) {
    return { meta: {}, body: raw };
  }
  const block = raw.slice(4, end);
  const meta = {};
  for (const line of block.split("\n")) {
    const match = line.match(/^([A-Za-z0-9_-]+):\s*(.+)$/);
    if (match) {
      meta[match[1]] = match[2].trim().replace(/^["']|["']$/g, "");
    }
  }
  return { meta, body: raw.slice(end + 5).trim() };
}

function headingFromBody(body, fallback) {
  const match = body.match(/^#\s+(.+)$/m);
  return match ? match[1].trim() : fallback;
}

export function writeLlmsFiles(srcDir, outDir, siteUrl) {
  const pages = walkMarkdown(srcDir)
    .map((file) => {
      const rel = relative(srcDir, file).replace(/\\/g, "/");
      const raw = readFileSync(file, "utf8");
      const { meta, body: markdown } = parseFrontmatter(raw);
      // Include the downloadable example and every choice in the text edition.
      const body = markdown
        .replace(/^<<< @\/public\/hello\/flake\.nix$/m, () =>
          [
            "```nix",
            readFileSync(join(srcDir, "public/hello/flake.nix"), "utf8").trimEnd(),
            "```",
          ].join("\n"),
        )
        .replace(/^<template #(\w+)>$/gm, "### jdix $1")
        .replace(/^<\/?(?:CommandChooser|template)>$/gm, "");
      if (rel === "index.md") {
        return null;
      }
      const route = "/" + rel.replace(/(^|\/)index\.md$/, "$1").replace(/\.md$/, "");
      const title = meta.title || headingFromBody(body, route);
      const description = meta.description || "";
      return { rel, route, url: new URL(route, `${siteUrl}/`).toString(), title, description, body };
    })
    .filter(Boolean);

  const indexLines = [
    "# jdix",
    "",
    "> Run tools from nixpkgs, enter development shells and build flakes on Linux and macOS without installing Nix. jdix is an MIT-licensed Rust CLI and library.",
    "",
    "## Documentation",
    "",
    ...pages.map((p) =>
      p.description
        ? `- [${p.title}](${p.url}): ${p.description}`
        : `- [${p.title}](${p.url})`,
    ),
    "",
    "## Full text",
    "",
    `- [Complete documentation (single file)](${siteUrl}/llms-full.txt)`,
    "",
  ];

  const fullParts = [
    "# jdix Documentation",
    "",
    `Source: ${siteUrl}`,
    "",
    ...pages.flatMap((p) => [
      "---",
      "",
      `<!-- ${p.url} -->`,
      "",
      p.body,
      "",
    ]),
  ];

  writeFileSync(resolve(outDir, "llms.txt"), indexLines.join("\n"));
  writeFileSync(resolve(outDir, "llms-full.txt"), fullParts.join("\n"));
}
