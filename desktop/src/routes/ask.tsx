import { createFileRoute } from "@tanstack/react-router";

import { LibraryAskPage } from "~/components/chat/library-ask-page";

export type LibraryAskSearch = {
  mode?: string;
  prompt?: string;
  thread?: string;
};

export const Route = createFileRoute("/ask")({
  validateSearch: (search: Record<string, unknown>): LibraryAskSearch => ({
    mode: typeof search.mode === "string" ? search.mode : undefined,
    prompt: typeof search.prompt === "string" ? search.prompt : undefined,
    thread: typeof search.thread === "string" ? search.thread : undefined,
  }),
  component: LibraryAskPage,
});
