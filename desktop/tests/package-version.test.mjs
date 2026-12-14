import assert from "node:assert/strict";
import test from "node:test";

import {
  packageVersionError,
  readPackageVersions,
  repoRoot,
} from "../scripts/check-package-version.mjs";

test("the package files on disk agree", () => {
  assert.equal(packageVersionError(readPackageVersions(repoRoot)), null);
});

test("rejects the 2.3.0 bump that left arbor-worker at 2.2.0 (f8f8641b)", () => {
  const error = packageVersionError({
    "python/src/arbor_worker/__init__.py": "2.2.0",
    "python/pyproject.toml": "2.3.0",
    "desktop/package.json": "2.3.0",
    "desktop/package-lock.json": "2.3.0",
    "desktop/package-lock.json#packages": "2.3.0",
    "desktop/src-tauri/Cargo.toml": "2.3.0",
    "desktop/src-tauri/Cargo.lock": "2.3.0",
    "desktop/src-tauri/tauri.conf.json": "2.3.0",
    "CHANGELOG.md": "2.3.0",
  });
  assert.match(error, /__init__\.py: 2\.2\.0/);
  assert.match(error, /pyproject\.toml: 2\.3\.0/);
  assert.match(error, /arbor-worker --version reads python\/src\/arbor_worker\/__init__\.py/);
});

test("rejects the 2.1.0 bump that left arbor-worker at 2.0.0 (4e25411c)", () => {
  const error = packageVersionError({
    "python/src/arbor_worker/__init__.py": "2.0.0",
    "python/pyproject.toml": "2.1.0",
    "desktop/package.json": "2.1.0",
    "desktop/package-lock.json": "3.0.0",
    "desktop/package-lock.json#packages": "3.0.0",
    "desktop/src-tauri/Cargo.toml": "2.1.0",
    "desktop/src-tauri/Cargo.lock": "2.1.0",
    "desktop/src-tauri/tauri.conf.json": "2.1.0",
    "CHANGELOG.md": "(missing)",
  });
  assert.match(error, /__init__\.py: 2\.0\.0/);
  assert.match(error, /package-lock\.json: 3\.0\.0/);
  assert.match(error, /CHANGELOG\.md: \(missing\)/);
});

test("accepts one version across the package files", () => {
  assert.equal(
    packageVersionError({
      "python/src/arbor_worker/__init__.py": "0.6.2",
      "python/pyproject.toml": "0.6.2",
    }),
    null,
  );
});
