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

test("names the file that lags and the worker file arbor-worker --version reads", () => {
  const error = packageVersionError({
    "python/src/arbor_worker/__init__.py": "2.2.0",
    "python/pyproject.toml": "2.3.0",
    "python/uv.lock": "2.3.0",
    "desktop/package.json": "2.3.0",
  });
  assert.equal(
    error,
    [
      "Package versions must be one number.",
      "arbor-worker --version reads python/src/arbor_worker/__init__.py, so that file counts too.",
      "Set every file below to the same version.",
      "python/src/arbor_worker/__init__.py: 2.2.0",
      "python/pyproject.toml: 2.3.0",
      "python/uv.lock: 2.3.0",
      "desktop/package.json: 2.3.0",
    ].join("\n"),
  );
});
