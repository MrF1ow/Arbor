import { useQueries } from "@tanstack/react-query";
import { AudioLines } from "lucide-react";
import { toast } from "sonner";

import { Button } from "~/components/ui/button";
import { courseDisplayName } from "~/domain/course";
import type { DigestInfo } from "~/domain/types";
import { buildVoicePrompt } from "~/domain/voice-prompt";
import { invoke } from "~/lib/ipc";
import { qk } from "~/lib/queries/keys";

/**
 * Copies a prompt for an AI app's voice mode that limits the conversation to this class's digested
 * lectures: the ticked ones, or every lecture when none are ticked. The notes are read ahead of the
 * click so the copy happens inside the click (WebKit refuses a clipboard write after an await).
 */
export function VoicePromptButton({
  root,
  course,
  digests,
  ticked,
}: {
  root: string | null;
  course: string;
  digests: DigestInfo[] | undefined;
  /** Course-prefixed digest paths of the ticked lectures; empty means the whole class. */
  ticked: string[];
}) {
  const scoped = ticked.length > 0 ? (digests ?? []).filter((d) => ticked.includes(d.path)) : (digests ?? []);
  const notes = useQueries({
    queries: scoped.map((digest) => ({
      queryKey: qk.markdown(root ?? "", digest.path),
      enabled: Boolean(root),
      queryFn: () => invoke<string>("read_markdown", { root: root!, relativePath: digest.path }),
    })),
  });

  if (scoped.length === 0) {
    return null;
  }
  const ready = notes.every((note) => note.data !== undefined);
  const failed = notes.some((note) => note.isError);
  const label = ticked.length > 0 ? `Copy a voice prompt for ${scoped.length} ticked lecture${scoped.length === 1 ? "" : "s"}` : "Copy a voice prompt for this class";

  const copy = async () => {
    if (failed) {
      toast.error("Couldn't read the lecture notes");
      return;
    }
    const prompt = buildVoicePrompt(
      courseDisplayName(course),
      scoped.map((digest, index) => ({ title: digest.title, markdown: notes[index]!.data ?? "" })),
    );
    try {
      await navigator.clipboard.writeText(prompt);
      toast.success("Voice prompt copied", { description: "Paste it into your AI app, then start voice mode." });
    } catch {
      toast.error("Couldn't copy the voice prompt");
    }
  };

  return (
    <Button
      variant="ghost"
      size="sm"
      aria-label={label}
      title={label}
      disabled={!ready && !failed}
      onClick={() => void copy()}
    >
      <AudioLines aria-hidden />
      Voice prompt
    </Button>
  );
}
