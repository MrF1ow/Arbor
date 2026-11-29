import { act, cleanup, fireEvent, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import type { InvokeArgs } from "@tauri-apps/api/core";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { LIBRARY_CHAT_SCOPE } from "~/domain/chat";
import { resetAuthRefreshForTests } from "~/lib/auth-refresh";
import { resetChatDraftsStoreForTests } from "~/stores/chat-drafts-store";
import { resetChatLiveStoreForTests } from "~/stores/chat-live-store";
import { useUiStore } from "~/stores/ui-store";
import { emitToChannel, parseMockChannelId } from "~/test/emit-to-channel";
import { clearTauriMocks } from "~/test/mock-ipc";
import {
  clearMockIpcLog,
  getMockIpcCalls,
  resetMockChatHistoryForTests,
  resetMockHandlerTimers,
} from "~/test/mock-handlers";
import { fixtureDigests } from "~/test/fixtures/data";
import { renderAppAtRoute } from "~/test/render";

async function waitForLibraryAsk() {
  await waitFor(
    () => {
      expect(screen.getByTestId("library-ask")).toBeInTheDocument();
      expect(screen.getByText("Ask your library")).toBeInTheDocument();
    },
    { timeout: 8000 },
  );
}

async function send(question: string) {
  // The chat view remounts once the active library is known: type into the one on screen.
  await waitFor(
    () => {
      const textarea = within(screen.getByTestId("chat-view")).getByLabelText("Chat message");
      fireEvent.change(textarea, { target: { value: question } });
      expect(textarea).toHaveValue(question);
    },
    { timeout: 8000 },
  );
  await act(async () => {
    await Promise.resolve();
  });
  const view = screen.getByTestId("chat-view");
  await waitFor(() => expect(within(view).getByRole("button", { name: "Send" })).not.toBeDisabled());
  fireEvent.click(within(view).getByRole("button", { name: "Send" }));
}

describe("library-wide Ask", { timeout: 30000 }, () => {
  beforeEach(() => {
    vi.useRealTimers();
    resetAuthRefreshForTests();
    resetChatLiveStoreForTests();
    resetChatDraftsStoreForTests();
    localStorage.clear();
    useUiStore.setState({ sidebarOpen: true, sidebarTouched: true, chatThreadsOpen: true });
    clearMockIpcLog();
    resetMockChatHistoryForTests();
  });

  afterEach(() => {
    cleanup();
    resetMockHandlerTimers();
    clearTauriMocks();
    vi.restoreAllMocks();
  });

  it("asks the whole library: no class, lectures or passage go with the question", async () => {
    await renderAppAtRoute("/ask");
    await waitForLibraryAsk();
    expect(screen.getByLabelText("Chat message")).toHaveAttribute(
      "placeholder",
      "Ask about any of your classes…",
    );
    // Study artifacts are made inside a class, so the library Ask has no generate row.
    expect(screen.queryByRole("button", { name: "Generate study artifact" })).toBeNull();

    await send("What do my classes have in common?");
    await waitFor(() => expect(getMockIpcCalls().some((c) => c.cmd === "start_chat")).toBe(true));
    const start = getMockIpcCalls().find((c) => c.cmd === "start_chat")!;
    const args = start.args as Record<string, unknown>;
    expect(args.course).toBe(LIBRARY_CHAT_SCOPE);
    expect(args.digests).toBeUndefined();
    expect(args.focus).toBeUndefined();
    const created = getMockIpcCalls().find((c) => c.cmd === "create_chat_thread")!;
    expect((created.args as Record<string, unknown>).course).toBe(LIBRARY_CHAT_SCOPE);
    await waitFor(() => expect(screen.getByTestId("chat-status")).toHaveTextContent("Done"));
    // The answer cites one Cell Biology lecture: cards can be made in that class.
    const makeCards = await screen.findByRole("button", { name: "Make cards from this" });
    await waitFor(() => expect(makeCards).not.toBeDisabled());
    fireEvent.click(makeCards);
    await waitFor(() =>
      expect(getMockIpcCalls().some((c) => c.cmd === "start_study_job")).toBe(true),
    );
    const job = getMockIpcCalls().find((c) => c.cmd === "start_study_job")!;
    expect((job.args as Record<string, unknown>).course).toBe("cell-biology");
  });

  it("names each source's class and opens it in that class", async () => {
    const user = userEvent.setup();
    const chemLecture = {
      title: "Alkenes",
      date: "2026-09-14",
      path: "organic-chemistry-ii/digests/2026-09-14-alkenes.md",
    };
    const app = await renderAppAtRoute("/ask", {
      list_digests: (args?: InvokeArgs) => {
        const course = (args as { course?: string }).course;
        if (course === "cell-biology") return fixtureDigests;
        return course === "organic-chemistry-ii" ? [chemLecture] : [];
      },
      start_chat: (args?: InvokeArgs) => {
        const channelId = parseMockChannelId((args as { onEvent?: unknown }).onEvent);
        if (channelId != null) {
          emitToChannel(channelId, { type: "chat_retrieved" }, 0);
          emitToChannel(
            channelId,
            {
              type: "chat_done",
              markdown: "Membranes [1] and the course [2].",
              supported: true,
              citations: [
                {
                  digest_path: "cell-biology/digests/2026-09-12-membranes.md",
                  heading_id: "membrane-structure",
                },
                { digest_path: chemLecture.path, heading_id: "addition" },
                { digest_path: "linear-algebra/course.md", heading_id: "" },
              ],
            },
            1,
          );
          emitToChannel(channelId, { type: "worker_exit", code: 0 }, 2);
        }
        return null;
      },
    });
    await waitForLibraryAsk();
    await send("Compare");
    const chip = await screen.findByRole("button", { name: /^Cell Biology · / }, { timeout: 8000 });
    expect(screen.getByRole("button", { name: /^Organic Chemistry II · Alkenes/ })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /^Linear Algebra · Course overview/ })).toBeInTheDocument();
    // The cited lectures come from two classes: there is no single class to make cards in.
    expect(screen.getByRole("button", { name: "Make cards from this" })).toBeDisabled();
    await user.click(chip);
    await waitFor(() =>
      expect(app.router.state.location.pathname).toMatch(/^\/course\/cell-biology\/read\//),
    );
  });

  it("the class select narrows Ask to one class", async () => {
    const user = userEvent.setup();
    const app = await renderAppAtRoute("/ask");
    await waitForLibraryAsk();
    const select = screen.getByRole("combobox", { name: "Course" });
    expect(select).toHaveTextContent("All classes");
    await user.click(select);
    await user.click(await screen.findByRole("option", { name: /Cell Biology/ }));
    await waitFor(() => expect(app.router.state.location.pathname).toBe("/course/cell-biology/ask"));
  });

  it("a class's Ask widens back to all classes", async () => {
    const user = userEvent.setup();
    const app = await renderAppAtRoute("/course/cell-biology/ask");
    await waitFor(() => expect(screen.getByTestId("chat-view")).toBeInTheDocument(), { timeout: 8000 });
    await user.click(await screen.findByRole("combobox", { name: "Course" }));
    await user.click(await screen.findByRole("option", { name: "All classes" }));
    await waitFor(() => expect(app.router.state.location.pathname).toBe("/ask"));
  });

  it("the sidebar opens Ask for the whole library", async () => {
    const user = userEvent.setup();
    const app = await renderAppAtRoute("/");
    const row = await screen.findByRole("link", { name: "Ask" }, { timeout: 8000 });
    await user.click(row);
    await waitForLibraryAsk();
    expect(app.router.state.location.pathname).toBe("/ask");
  });
});
