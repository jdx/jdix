// Verify the built site has distinct 1200x630 PNG social previews, consistent
// Open Graph and Twitter metadata, canonical URLs, JSON-LD, and llms.txt files.
import assert from "node:assert/strict";
import { existsSync, readFileSync, readdirSync } from "node:fs";
import { join, resolve } from "node:path";

const root = resolve(process.argv[2] || ".vitepress/dist");

const metaTags = (html) =>
  [...html.matchAll(/<meta\b[^>]*>/g)].map(([tag]) =>
    Object.fromEntries(
      [...tag.matchAll(/([\w:-]+)=(?:"([^"]*)"|'([^']*)'|([^\s>]+))/g)].map(
        ([, name, quoted, single, bare]) => [name, quoted ?? single ?? bare],
      ),
    ),
  );

const meta = (html, key) => {
  const matches = metaTags(html).filter(
    (tag) => tag.property === key || tag.name === key,
  );
  assert.equal(matches.length, 1, `Expected one ${key} tag`);
  return matches[0].content;
};

const walk = (dir) =>
  readdirSync(dir, { withFileTypes: true }).flatMap((entry) =>
    entry.isDirectory() ? walk(join(dir, entry.name)) : [join(dir, entry.name)],
  );

let pages = 0;
const images = new Set();

for (const file of walk(root).filter((f) => f.endsWith(".html"))) {
  if (file.endsWith("/404.html")) continue;
  const html = readFileSync(file, "utf8");
  assert.equal(meta(html, "og:title"), meta(html, "twitter:title"));
  assert.equal(meta(html, "og:description"), meta(html, "twitter:description"));
  const image = meta(html, "og:image");
  assert.equal(meta(html, "twitter:image"), image);
  assert.equal(meta(html, "twitter:image:alt"), meta(html, "og:image:alt"));
  assert.match(image, /^https:\/\/jdix\.jdx\.dev\/social\/[0-9a-f]{16}\.png$/);
  const png = readFileSync(join(root, new URL(image).pathname));
  assert.deepEqual([...png.subarray(0, 8)], [137, 80, 78, 71, 13, 10, 26, 10]);
  assert.equal(png.readUInt32BE(16), 1200);
  assert.equal(png.readUInt32BE(20), 630);
  assert.match(html, /<link rel="canonical" href="https:\/\/jdix\.jdx\.dev\//);
  assert.match(html, /application\/ld\+json/);
  images.add(image);
  pages++;
}

assert.ok(pages >= 10, `Expected at least 10 built pages, found ${pages}`);
assert.ok(images.size > 1, "Pages should have distinct social card images");

for (const file of ["llms.txt", "llms-full.txt"]) {
  const full = join(root, file);
  assert.ok(existsSync(full), `Missing ${file} in built site`);
  assert.ok(readFileSync(full, "utf8").length > 500, `${file} is unexpectedly small`);
}

console.log(
  `Verified social cards, metadata, and llms.txt across ${pages} documentation pages.`,
);
