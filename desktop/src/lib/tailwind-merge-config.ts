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

export function themeTokenNames(css: string, prefix: string): string[] {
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

export function createTwMerge(css: string) {
  if (!css.includes("@theme")) {
    throw new Error(
      "cn() reads custom classes from desktop/src/index.css. The import was empty, so a class such as top-palette-top stays beside top-1/2 and the stylesheet order wins. Import index.css as raw text; Vitest stubs that import unless test.css.include matches index.css.",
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
