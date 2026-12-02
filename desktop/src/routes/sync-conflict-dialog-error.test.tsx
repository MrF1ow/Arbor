// Ported from council probe dlg (P4 r2, C11): the conflict dialog host outlives each dialog, so an
// Abort error from one library must not show up in the next dialog. The second describe ports the
// r3 probes (C16): a request still running when the user moved on to another library's dialog
// must not change that dialog when it answers.
import { emit } from "@tauri-apps/api/event";
import { act, cleanup, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { resetSaveSettingsChainForTests } from "~/lib/queries/settings";
import { resetSyncUiStoreForTests, useSyncUiStore } from "~/stores/sync-ui-store";
import { FIXTURE_ROOT_FALL, FIXTURE_ROOT_SHARED } from "~/test/fixtures/data";
import { clearMockIpcLog, getMockIpcCalls } from "~/test/mock-handlers";
import { clearTauriMocks } from "~/test/mock-ipc";
import { renderAppAtRoute } from "~/test/render";

function session(root: string) {
  return {
    files: [
      { path: "notes.md", binary: false, mine: `mine of ${root}`, theirs: "t", choice: null },
    ],
  };
}

async function openFallDialogAndFailAbort(user: ReturnType<typeof userEvent.setup>) {
  useSyncUiStore.getState().openSyncConflict(FIXTURE_ROOT_FALL);
  await renderAppAtRoute("/settings/sync", {
    read_sync_conflict: (args) => session((args as { root: string }).root),
    sync_abort: () => {
      throw new Error("abort failed for fall");
    },
  });
  const dialog = await screen.findByTestId("sync-conflict-dialog");
  await within(dialog).findByLabelText("Resolved text");
  await user.click(within(dialog).getByText("Abort sync"));
  await within(dialog).findByTestId("sync-conflict-error");
}

async function closeDialog(user: ReturnType<typeof userEvent.setup>) {
  await user.click(
    within(screen.getByTestId("sync-conflict-dialog")).getByText("Close", { selector: "button" }),
  );
  await waitFor(() => expect(screen.queryByTestId("sync-conflict-dialog")).not.toBeInTheDocument());
}

describe("the sync conflict dialog's error across dialogs", () => {
  beforeEach(() => {
    resetSaveSettingsChainForTests();
    resetSyncUiStoreForTests();
  });

  afterEach(() => {
    cleanup();
    clearTauriMocks();
  });

  it("an error from one library's dialog does not show in another library's dialog", async () => {
    const user = userEvent.setup();
    await openFallDialogAndFailAbort(user);
    await emit("arbor://sync-state", { root: FIXTURE_ROOT_SHARED, state: "conflict", running: 0 });
    await closeDialog(user);

    await user.click(
      await screen.findByRole("button", { name: "Resolve conflicts in Shared · Study group" }),
    );
    const second = await screen.findByTestId("sync-conflict-dialog");
    await within(second).findByLabelText("Resolved text");
    expect(within(second).queryByTestId("sync-conflict-error")).toBeNull();
  });

  it("an error from a dialog that was closed does not come back when the same library reopens", async () => {
    const user = userEvent.setup();
    await openFallDialogAndFailAbort(user);
    await closeDialog(user);

    act(() => useSyncUiStore.getState().openSyncConflict(FIXTURE_ROOT_FALL));
    const again = await screen.findByTestId("sync-conflict-dialog");
    await within(again).findByLabelText("Resolved text");
    expect(within(again).queryByTestId("sync-conflict-error")).toBeNull();
  });
});

// C16 (council P4 r3, Opus probe zz-probe-c11 and Sonnet probes dlg-inflight and dlg-inflight2)
describe("a request of a closed conflict dialog answering after another library's dialog opened", () => {
  beforeEach(() => {
    resetSaveSettingsChainForTests();
    resetSyncUiStoreForTests();
  });

  afterEach(() => {
    cleanup();
    clearTauriMocks();
  });

  const later = (ms: number, outcome: "resolve" | "reject", value: unknown) =>
    new Promise((resolve, reject) =>
      setTimeout(() => (outcome === "resolve" ? resolve(value) : reject(new Error("fall failed"))), ms),
    );

  /** Fall's dialog sends a request (the button), the user closes it and opens Shared's dialog. */
  async function sendFromFallThenOpenShared(
    user: ReturnType<typeof userEvent.setup>,
    button: string,
    handlers: Parameters<typeof renderAppAtRoute>[1],
  ) {
    useSyncUiStore.getState().openSyncConflict(FIXTURE_ROOT_FALL);
    await renderAppAtRoute("/settings/sync", {
      read_sync_conflict: (args) => session((args as { root: string }).root),
      ...handlers,
    });
    const dialog = await screen.findByTestId("sync-conflict-dialog");
    await within(dialog).findByLabelText("Resolved text");
    await user.click(within(dialog).getByText(button));
    await emit("arbor://sync-state", { root: FIXTURE_ROOT_SHARED, state: "conflict", running: 0 });
    await closeDialog(user);
    await user.click(
      await screen.findByRole("button", { name: "Resolve conflicts in Shared · Study group" }),
    );
    const second = await screen.findByTestId("sync-conflict-dialog");
    await within(second).findByLabelText("Resolved text");
    expect(within(second).getByTestId("sync-conflict-library").textContent).toContain("Shared");
    return second;
  }

  const waitForAnswer = () => new Promise((resolve) => setTimeout(resolve, 900));

  async function typeDraft(user: ReturnType<typeof userEvent.setup>, dialog: HTMLElement) {
    const editor = within(dialog).getByLabelText("Resolved text");
    await user.clear(editor);
    await user.type(editor, "my B draft");
  }

  function expectSharedDialogOpenWithDraft() {
    expect(useSyncUiStore.getState().syncConflictRoot).toBe(FIXTURE_ROOT_SHARED);
    const dialog = screen.getByTestId("sync-conflict-dialog");
    expect(within(dialog).getByLabelText("Resolved text")).toHaveValue("my B draft");
    expect(within(dialog).queryByTestId("sync-conflict-error")).toBeNull();
  }

  it("an Abort that fails after the user moved on does not show its error in the other dialog", async () => {
    const user = userEvent.setup();
    const second = await sendFromFallThenOpenShared(user, "Abort sync", {
      sync_abort: () => later(600, "reject", null),
    });
    await waitForAnswer();
    expect(within(second).queryByTestId("sync-conflict-error")).toBeNull();
  });

  it("an Abort that succeeds after the user moved on leaves the other dialog and its draft open", async () => {
    const user = userEvent.setup();
    const second = await sendFromFallThenOpenShared(user, "Abort sync", {
      sync_abort: () => later(600, "resolve", { ok: true, action: "aborted", head_changed: false }),
    });
    await typeDraft(user, second);
    await waitForAnswer();
    expectSharedDialogOpenWithDraft();
  });

  it("a Continue that succeeds after the user moved on leaves the other dialog and its draft open, and still reloads its own library", async () => {
    const user = userEvent.setup();
    clearMockIpcLog();
    const second = await sendFromFallThenOpenShared(user, "Continue sync", {
      sync_continue: () => later(600, "resolve", { ok: true, action: "integrated", head_changed: true }),
    });
    await typeDraft(user, second);
    await waitForAnswer();
    expectSharedDialogOpenWithDraft();
    expect(getMockIpcCalls().some((c) => c.cmd === "sync_continue")).toBe(true);
  });

  it("a Continue that fails after the user moved on does not show its error in the other dialog", async () => {
    const user = userEvent.setup();
    const second = await sendFromFallThenOpenShared(user, "Continue sync", {
      sync_continue: () => later(600, "reject", null),
    });
    await waitForAnswer();
    expect(within(second).queryByTestId("sync-conflict-error")).toBeNull();
  });

  it("a Use mine that fails after the user moved on does not show its error in the other dialog", async () => {
    const user = userEvent.setup();
    const second = await sendFromFallThenOpenShared(user, "Use mine", {
      sync_resolve: () => later(600, "reject", null),
    });
    await waitForAnswer();
    expect(within(second).queryByTestId("sync-conflict-error")).toBeNull();
  });

  it("an Abort that succeeds while its own dialog is still open closes it", async () => {
    const user = userEvent.setup();
    useSyncUiStore.getState().openSyncConflict(FIXTURE_ROOT_FALL);
    await renderAppAtRoute("/settings/sync", {
      read_sync_conflict: (args) => session((args as { root: string }).root),
      sync_abort: () => later(100, "resolve", { ok: true, action: "aborted", head_changed: false }),
    });
    const dialog = await screen.findByTestId("sync-conflict-dialog");
    await within(dialog).findByLabelText("Resolved text");
    await user.click(within(dialog).getByText("Abort sync"));
    await waitFor(() => expect(useSyncUiStore.getState().syncConflictRoot).toBeNull());
  });
});
