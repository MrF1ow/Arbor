import { describe, expect, it } from "vitest";

import {
  appUpdatePillLabel,
  canCheck,
  checkFailed,
  checkFinished,
  checkStarted,
  downloadFailed,
  downloadFinished,
  downloadPercent,
  downloadProgressed,
  downloadStarted,
  INITIAL_APP_UPDATE_STATE,
  installFailed,
  installStarted,
  type AppUpdateState,
} from "~/domain/app-update";

const ready: AppUpdateState = { ...INITIAL_APP_UPDATE_STATE, currentVersion: "0.7.0" };
const update = { version: "0.7.1", notes: "Fixes", date: null };

describe("app update transitions", () => {
  it("does not check before the version is known or when the build can't update", () => {
    expect(canCheck(INITIAL_APP_UPDATE_STATE)).toBe(false);
    expect(canCheck({ ...ready, disabledReason: "dev" })).toBe(false);
    expect(canCheck(ready)).toBe(true);
  });

  it("offers a found update, then downloads it with progress", () => {
    let s = checkFinished(checkStarted(ready), update, 1);
    expect(s.phase).toBe("available");
    expect(appUpdatePillLabel(s)).toBe("Update to 0.7.1");
    s = downloadStarted(s);
    expect(appUpdatePillLabel(s)).toBe("Downloading update…");
    s = downloadProgressed(s, 50, 200);
    expect(appUpdatePillLabel(s)).toBe("Downloading update… 25%");
    s = downloadFinished(s);
    expect(s.phase).toBe("downloaded");
    expect(appUpdatePillLabel(s)).toBe("Restart to update");
  });

  it("never checks over a download in progress or finished", () => {
    const available = checkFinished(ready, update, 1);
    expect(canCheck(downloadStarted(available))).toBe(false);
    expect(canCheck(downloadFinished(downloadStarted(available)))).toBe(false);
  });

  it("keeps a found update on offer when a later check fails", () => {
    const s = checkFailed(checkStarted(checkFinished(ready, update, 1)), "offline", 2);
    expect(s.phase).toBe("available");
    expect(s.error).toBe("offline");
    expect(checkFailed(checkStarted(ready), "offline", 2).phase).toBe("idle");
  });

  it("returns to the offer after a failed download and to the download after a refused install", () => {
    const available = checkFinished(ready, update, 1);
    expect(downloadFailed(downloadStarted(available), "net").phase).toBe("available");
    const downloaded = downloadFinished(downloadStarted(available));
    const refused = installFailed(installStarted(downloaded), "1 job is still running");
    expect(refused.phase).toBe("downloaded");
    expect(refused.error).toBe("1 job is still running");
  });

  it("shows nothing when up to date", () => {
    expect(appUpdatePillLabel(checkFinished(ready, null, 1))).toBeNull();
  });

  it("caps the percent and hides it while the size is unknown", () => {
    expect(downloadPercent({ downloaded: 10, total: null })).toBeNull();
    expect(downloadPercent({ downloaded: 300, total: 200 })).toBe(100);
  });
});
