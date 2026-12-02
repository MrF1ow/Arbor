// Ported from council probe B (P4 r1, C6): a conflict reported for a second library while the user
// resolves the first one's must not swap the dialog under them.
import { emit } from "@tauri-apps/api/event";
import { cleanup, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { resetSaveSettingsChainForTests } from "~/lib/queries/settings";
import { resetSyncUiStoreForTests, useSyncUiStore } from "~/stores/sync-ui-store";
import { FIXTURE_ROOT_FALL, FIXTURE_ROOT_SHARED } from "~/test/fixtures/data";
import { clearTauriMocks } from "~/test/mock-ipc";
import { renderAppAtRoute } from "~/test/render";

const SHARED_BANNER = "sync-conflict-banner-Shared · Study group";

function session(root: string) {
  return {
    files: [
      { path: `${root}/notes.md`, binary: false, mine: `mine of ${root}`, theirs: "t", choice: null },
    ],
  };
}

describe("a sync conflict in a second library while the first one's dialog is open", () => {
  beforeEach(() => {
    resetSaveSettingsChainForTests();
    resetSyncUiStoreForTests();
  });

  afterEach(() => {
    cleanup();
    clearTauriMocks();
  });

  it("keeps the open dialog and its draft, and the second library's banner opens it once the first closes", async () => {
    const user = userEvent.setup();
    useSyncUiStore.getState().openSyncConflict(FIXTURE_ROOT_FALL);
    await renderAppAtRoute("/settings/sync", {
      read_sync_conflict: (args) => session((args as { root: string }).root),
    });
    const dialog = await screen.findByTestId("sync-conflict-dialog");
    const box = await within(dialog).findByLabelText("Resolved text");
    await user.clear(box);
    await user.type(box, "my careful merge");

    // The shared library reports its own conflict: the bridge's event and its sync-state.
    await emit("arbor://progress", {
      root: FIXTURE_ROOT_SHARED,
      job_id: "job-x",
      line: JSON.stringify({ type: "sync_conflict", files: ["a.md"], message: "Sync conflict in: a.md" }),
    });
    await emit("arbor://sync-state", { root: FIXTURE_ROOT_SHARED, state: "conflict", running: 0 });

    // The second library has its banner; the dialog is still the first library's, draft intact.
    await waitFor(() => expect(screen.getByTestId(SHARED_BANNER)).toBeInTheDocument());
    expect(useSyncUiStore.getState().syncConflictRoot).toBe(FIXTURE_ROOT_FALL);
    const still = within(screen.getByTestId("sync-conflict-dialog")).getByLabelText("Resolved text");
    expect((still as HTMLTextAreaElement).value).toBe("my careful merge");

    // Closing the first dialog frees the second library's banner to open its own.
    await user.click(within(screen.getByTestId("sync-conflict-dialog")).getByText("Close", { selector: "button" }));
    await waitFor(() => expect(screen.queryByTestId("sync-conflict-dialog")).not.toBeInTheDocument());
    await user.click(screen.getByRole("button", { name: "Resolve conflicts in Shared · Study group" }));
    const second = await screen.findByTestId("sync-conflict-dialog");
    expect(useSyncUiStore.getState().syncConflictRoot).toBe(FIXTURE_ROOT_SHARED);
    expect(within(second).getByTestId("sync-conflict-library")).toHaveTextContent("Shared · Study group");
  });
});
