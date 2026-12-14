import { describe, expect, it } from "vitest";

import indexCss from "../index.css?raw";
import { createTwMerge, themeTokenNames } from "./tailwind-merge-config";
import { cn } from "./utils";

describe("theme tokens are the tailwind-merge scale", () => {
  it("reads --spacing-palette-top from the theme, the class 42b8d49 had to register by hand", () => {
    const merge = createTwMerge("@theme {\n  --spacing-palette-top: 15vh;\n}\n");
    expect(merge("top-1/2 top-palette-top")).toBe("top-palette-top");
  });

  it("leaves top-1/2 in place when the theme does not define that offset", () => {
    const merge = createTwMerge("@theme {\n  --spacing-header: 52px;\n}\n");
    expect(merge("top-1/2 top-palette-top")).toBe("top-1/2 top-palette-top");
  });

  it("lets every spacing token replace a default max-height", () => {
    for (const name of themeTokenNames(indexCss, "spacing")) {
      expect(cn("max-h-72", `max-h-${name}`), name).toBe(`max-h-${name}`);
    }
    expect(themeTokenNames(indexCss, "spacing")).toContain("dialog-tall");
  });

  it("lets every container, text, z, shadow, radius, ease and duration token win its group", () => {
    for (const name of themeTokenNames(indexCss, "container")) {
      expect(cn("max-w-sm", `max-w-${name}`), name).toBe(`max-w-${name}`);
    }
    for (const name of themeTokenNames(indexCss, "text")) {
      expect(cn("text-sm", `text-${name}`), name).toBe(`text-${name}`);
      expect(cn(`text-${name}`, "text-muted-foreground")).toBe(
        `text-${name} text-muted-foreground`,
      );
    }
    for (const name of indexCss.match(/@utility\s+text-([a-z0-9-]+)\s*\{/g) ?? []) {
      const token = name.match(/text-([a-z0-9-]+)/)?.[1];
      expect(token, name).toBeTruthy();
      expect(cn("text-sm", `text-${token}`)).toBe(`text-${token}`);
    }
    for (const name of themeTokenNames(indexCss, "z-index")) {
      expect(cn("z-10", `z-${name}`), name).toBe(`z-${name}`);
    }
    for (const name of themeTokenNames(indexCss, "shadow")) {
      expect(cn("shadow-md", `shadow-${name}`), name).toBe(`shadow-${name}`);
    }
    for (const name of themeTokenNames(indexCss, "radius")) {
      expect(cn("rounded-md", `rounded-${name}`), name).toBe(`rounded-${name}`);
    }
    for (const name of themeTokenNames(indexCss, "ease")) {
      expect(cn("ease-linear", `ease-${name}`), name).toBe(`ease-${name}`);
    }
    for (const name of themeTokenNames(indexCss, "transition-duration")) {
      expect(cn("duration-75", `duration-${name}`), name).toBe(`duration-${name}`);
    }
  });
});
