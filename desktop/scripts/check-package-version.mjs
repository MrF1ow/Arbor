import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
export const repoRoot = path.resolve(here, "../..");

const FIX = [
  "Package versions must be one number.",
  "arbor-worker --version reads python/src/arbor_worker/__init__.py, so that file counts too.",
  "Set every file below to the same version.",
];

function quoted(text, pattern) {
  const match = text.match(pattern);
  return match?.[1] ?? "(missing)";
}

export function readPackageVersions(root) {
  const read = (rel) => fs.readFileSync(path.join(root, rel), "utf8");
  const pkg = JSON.parse(read("desktop/package.json"));
  const lock = JSON.parse(read("desktop/package-lock.json"));
  const tauri = JSON.parse(read("desktop/src-tauri/tauri.conf.json"));
  return {
    "python/src/arbor_worker/__init__.py": quoted(
      read("python/src/arbor_worker/__init__.py"),
      /__version__\s*=\s*"([^"]+)"/,
    ),
    "python/pyproject.toml": quoted(read("python/pyproject.toml"), /^version\s*=\s*"([^"]+)"/m),
    "python/uv.lock": quoted(read("python/uv.lock"), /name = "arbor-worker"\nversion = "([^"]+)"/),
    "desktop/package.json": pkg.version ?? "(missing)",
    "desktop/package-lock.json": lock.version ?? "(missing)",
    "desktop/package-lock.json#packages": lock.packages?.[""]?.version ?? "(missing)",
    "desktop/src-tauri/Cargo.toml": quoted(
      read("desktop/src-tauri/Cargo.toml"),
      /^version\s*=\s*"([^"]+)"/m,
    ),
    "desktop/src-tauri/Cargo.lock": quoted(
      read("desktop/src-tauri/Cargo.lock"),
      /\[\[package\]\]\nname = "desktop"\nversion = "([^"]+)"/,
    ),
    "desktop/src-tauri/tauri.conf.json": tauri.version ?? "(missing)",
    "CHANGELOG.md": quoted(read("CHANGELOG.md"), /\*\*Current package:\*\*\s*`([^`]+)`/),
  };
}

export function packageVersionError(versions) {
  const values = Object.values(versions);
  if (values.length > 0 && values.every((version) => version === values[0] && version !== "(missing)")) {
    return null;
  }
  const lines = Object.entries(versions).map(([file, version]) => `${file}: ${version}`);
  return [...FIX, ...lines].join("\n");
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const error = packageVersionError(readPackageVersions(process.argv[2] ?? repoRoot));
  if (error) {
    console.error(error);
    process.exit(1);
  }
}
