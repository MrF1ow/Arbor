import { extendTailwindMerge } from "tailwind-merge";

import indexCss from "../index.css?raw";

const TOKEN = "[a-z0-9]+(?:-[a-z0-9]+)*";

function themeBodies(css: string): string {
  const bodies: string[] = [];
  for (const match of css.matchAll(/@theme(?:\s+inline)?\s*\{/g)) {
    const start = match.index + match[0].length;
    let depth = 1;
    let i = start;
    while (i < css.length && depth > 0) {
      if (css[i] === "{") depth += 1;
      else if (css[i] === "}") depth -= 1;
      i += 1;
    }
    bodies.push(css.slice(start, i - 1));
  }
  return bodies.join("\n");
}

function themeTokenNames(css: string, prefix: string): string[] {
  const re = new RegExp(`--${prefix}-(${TOKEN})\\s*:`, "g");
  const names: string[] = [];
  for (const match of themeBodies(css).matchAll(re)) {
    const name = match[1];
    if (name) names.push(name);
  }
  return names;
}

function utilityNames(css: string, prefix: string): string[] {
  const re = new RegExp(`@utility\\s+${prefix}-(${TOKEN})\\s*\\{`, "g");
  const names: string[] = [];
  for (const match of css.matchAll(re)) {
    const name = match[1];
    if (name) names.push(name);
  }
  return names;
}

function unique(names: string[]): string[] {
  return [...new Set(names)];
}

function stripComments(css: string): string {
  return css.replace(/\/\*[\s\S]*?\*\//g, "");
}

export function createTwMerge(source: string) {
  const css = stripComments(source);
  if (themeBodies(css).trim() === "") {
    throw new Error(
      "cn(): index.css has no @theme block. Vitest stubs CSS imports unless test.css.include matches it.",
    );
  }
  const text = unique([...themeTokenNames(css, "text"), ...utilityNames(css, "text")]);
  return extendTailwindMerge({
    extend: {
      theme: {
        spacing: themeTokenNames(css, "spacing"),
        container: themeTokenNames(css, "container"),
        text,
        radius: themeTokenNames(css, "radius"),
        shadow: themeTokenNames(css, "shadow"),
        ease: themeTokenNames(css, "ease"),
        breakpoint: themeTokenNames(css, "breakpoint"),
      },
      classGroups: {
        z: [{ z: themeTokenNames(css, "z-index") }],
        duration: [{ duration: themeTokenNames(css, "transition-duration") }],
      },
    },
  });
}

export const twMerge = createTwMerge(indexCss);
