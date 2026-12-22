import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { socialCard, wrapTitle } from "./social-images.mjs";

describe("social-images", () => {
  it("wraps long titles within the card width", () => {
    const lines = wrapTitle(
      "An MIT-licensed reimplementation of Nix in Rust for developer machines",
    );
    assert.ok(lines.length >= 2 && lines.length <= 4);
  });

  it("produces deterministic hashed paths and escapes XML", () => {
    const a = socialCard("Caches & Catalog <signed>");
    const b = socialCard("Caches & Catalog <signed>");
    assert.equal(a.path, b.path);
    assert.match(a.path, /^social\/[0-9a-f]{16}\.png$/);
    assert.ok(a.svg.includes("&amp;"));
    assert.ok(a.svg.includes("&lt;signed&gt;"));
  });
});
