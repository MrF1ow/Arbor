import { describe, expect, it } from "vitest";

import { createTwMerge } from "./tailwind-merge-config";
import { cn } from "./utils";

describe("cn() takes its custom classes from index.css", () => {
  it.each([
    ["p-2", "p-sidebar"],
    ["w-64", "w-flashcards"],
    ["max-w-sm", "max-w-reading"],
    ["text-sm", "text-2xs"],
    ["text-sm", "text-display"],
    ["z-10", "z-dialog"],
    ["shadow-md", "shadow-card"],
    ["rounded-md", "rounded-xs"],
    ["ease-linear", "ease-out-soft"],
    ["duration-75", "duration-fast"],
  ])("%s then %s keeps only the token", (base, token) => {
    expect(cn(base, token)).toBe(token);
  });

  it("keeps a text style next to a text colour", () => {
    expect(cn("text-display", "text-muted-foreground")).toBe("text-display text-muted-foreground");
  });

  it("registers a spacing token from the stylesheet it is given", () => {
    const merge = createTwMerge("@theme {\n  --spacing-palette-top: 15vh;\n}\n");
    expect(merge("top-1/2 top-palette-top")).toBe("top-palette-top");
  });

  it("ignores a token that only appears in a comment", () => {
    const merge = createTwMerge("@theme {\n  --spacing-row: 30px;\n}\n/* --spacing-ghost: 1px; */");
    expect(merge("h-4 h-ghost")).toBe("h-4 h-ghost");
  });

  it.each(["", "/* @theme { --spacing-row: 30px; } */", "@theme {}"])(
    "throws when %j has no theme tokens",
    (css) => {
      expect(() => createTwMerge(css)).toThrow("index.css has no @theme block");
    },
  );
});
