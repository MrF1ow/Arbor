import { useNavigate, useSearch } from "@tanstack/react-router";
import { useEffect, useRef } from "react";

import { AskCourseSelect, ChatsColumn, ShowChatsButton } from "~/components/chat/chats-column";
import { ChatView } from "~/components/chat/chat-view";
import { LIBRARY_CHAT_SCOPE } from "~/domain/chat";
import { pickActiveRoot } from "~/lib/knowledge-root";
import { useChatThreads } from "~/lib/queries/chat";
import { useLibraryDigests } from "~/lib/queries/library";
import { useSettings } from "~/lib/queries/settings";

/**
 * Ask (`/ask`): questions about the whole active library. Answers draw on every class's notes;
 * the Class select narrows Ask to one class, where lectures and passages can scope it further.
 * Its chats are kept apart from every class's.
 */
export function LibraryAskPage() {
  const { mode, prompt, thread } = useSearch({ strict: false }) as {
    mode?: string;
    prompt?: string;
    thread?: string;
  };
  const navigate = useNavigate();
  const settings = useSettings();
  const activeRoot = pickActiveRoot(settings.data);
  const digests = useLibraryDigests(activeRoot);
  const threadsQuery = useChatThreads(activeRoot, LIBRARY_CHAT_SCOPE);
  const allowAutoSelectRef = useRef(!(mode || prompt || thread));

  useEffect(() => {
    if (mode || prompt || thread) {
      allowAutoSelectRef.current = false;
    }
  }, [activeRoot, mode, prompt, thread]);

  // Open on the newest chat unless the URL names a thread, a prompt or a mode.
  useEffect(() => {
    if (mode || prompt || thread || !allowAutoSelectRef.current) {
      return;
    }
    if (!threadsQuery.isFetched || (threadsQuery.data?.length ?? 0) === 0) {
      return;
    }
    allowAutoSelectRef.current = false;
    void navigate({
      to: ".",
      search: (prev: Record<string, unknown>) => ({ ...prev, thread: threadsQuery.data![0]!.id }),
      replace: true,
    });
  }, [thread, mode, prompt, threadsQuery.isFetched, threadsQuery.data, navigate]);

  const onSearchClear = () => {
    allowAutoSelectRef.current = false;
    void navigate({
      to: ".",
      search: (prev: Record<string, unknown>) => ({ ...prev, mode: undefined, prompt: undefined }),
      replace: true,
    });
  };

  const onModeSearchClear = () => {
    void navigate({
      to: ".",
      search: (prev: Record<string, unknown>) => ({ ...prev, mode: undefined }),
      replace: true,
    });
  };

  const onThreadChange = (nextThreadId: string, replace = false) => {
    void navigate({
      to: ".",
      search: (prev: Record<string, unknown>) => ({ ...prev, prompt: undefined, thread: nextThreadId }),
      replace,
    });
  };

  return (
    <div data-testid="library-ask" className="relative flex h-full min-h-0 flex-1 overflow-hidden">
      <ChatsColumn root={activeRoot} course={LIBRARY_CHAT_SCOPE} />
      <div className="relative flex min-h-0 min-w-0 flex-1 flex-col">
        <div className="flex h-14 shrink-0 items-center gap-3 border-b border-border px-6">
          <ShowChatsButton />
          <h1 className="shrink-0 truncate text-title text-foreground">Ask</h1>
          <p className="min-w-0 truncate text-small text-muted-foreground">All classes in this library</p>
          <div className="flex-1" />
          <AskCourseSelect root={activeRoot} course={LIBRARY_CHAT_SCOPE} />
        </div>
        <ChatView
          key={`${activeRoot ?? ""}|${thread ?? "new"}`}
          activeRoot={activeRoot}
          course={LIBRARY_CHAT_SCOPE}
          digests={digests}
          threadId={thread ?? null}
          modeParam={mode}
          promptParam={prompt}
          onSearchClear={onSearchClear}
          onModeSearchClear={onModeSearchClear}
          onThreadChange={onThreadChange}
        />
      </div>
    </div>
  );
}
