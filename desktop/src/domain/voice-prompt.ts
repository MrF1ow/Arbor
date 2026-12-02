import { stripLeadingH1 } from "~/domain/notes";

/** One digested lecture as it goes into a voice prompt. */
export interface VoicePromptLecture {
  title: string;
  markdown: string;
}

const ARBOR_MARKER = /<!--\s*\/?arbor-pages:[^>]*-->/gi;
const SOURCE_BOUNDARY = /^-----(BEGIN|END) LECTURE/gim;

/** A digest's notes without its title line or Arbor's page markers, trimmed. */
export function voicePromptBody(markdown: string): string {
  return stripLeadingH1(markdown.replace(/\r\n/g, "\n"))
    .replace(ARBOR_MARKER, "")
    // A lecture's own text must not be able to open or close a lecture block.
    .replace(SOURCE_BOUNDARY, "----- $1 LECTURE")
    .replace(/\n{3,}/g, "\n\n")
    .trim();
}

/**
 * A prompt to paste into an AI app's voice mode (which Arbor cannot drive): it tells the model to
 * talk the student through only the given digested lectures, and carries those lectures' notes.
 */
export function buildVoicePrompt(className: string, lectures: VoicePromptLecture[]): string {
  const list = lectures.map((lecture, index) => `${index + 1}. ${lecture.title}`).join("\n");
  const blocks = lectures
    .map(
      (lecture, index) =>
        `-----BEGIN LECTURE ${index + 1}: ${lecture.title}-----\n${voicePromptBody(lecture.markdown)}\n-----END LECTURE ${index + 1}-----`,
    )
    .join("\n\n");
  return `You are my study partner for the class "${className}". We are talking out loud in voice mode, so keep each turn short and conversational: no lists, tables, headings or markdown, and never read the notes back word for word.

Use ONLY the class material below as your reference. Do not add facts, examples or definitions that are not in it. If I ask about something the material does not cover, say it isn't in my notes and steer us back to what is. If you are unsure whether something is in the material, say so rather than guess.

How to run the session:
- Start by naming the lectures we can cover in one sentence and ask where I want to begin.
- Help me talk through the ideas: ask me to explain concepts in my own words, then correct or fill gaps from the material.
- Ask one question at a time and wait for my answer. Use the "Questions to Review" in the notes when they fit.
- If I'm stuck, give a small hint from the material before giving the answer.

Lectures (${lectures.length}):
${list}

${blocks}

When you're ready, greet me briefly and ask which lecture we should start with.`;
}
