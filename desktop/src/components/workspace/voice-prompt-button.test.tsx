import { screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it } from "vitest";

import { VoicePromptButton } from "~/components/workspace/voice-prompt-button";
import { clipboardWriteText } from "~/test/setup";
import { renderWithProviders } from "~/test/render";

const ROOT = "/lib";
const DIGESTS = [
  { title: "Cell theory", date: "2026-09-02", path: "cell-biology/digests/2026-09-02.md" },
  { title: "Apoptosis", date: "2026-11-03", path: "cell-biology/digests/2026-11-03.md" },
];
const NOTES: Record<string, string> = {
  "cell-biology/digests/2026-09-02.md": "# Cell theory\n\nAll life is cells.",
  "cell-biology/digests/2026-11-03.md": "# Apoptosis\n\nProgrammed death.",
};
const fixtures = {
  read_markdown: (args?: unknown) => NOTES[(args as { relativePath: string }).relativePath]!,
};

beforeEach(() => {
  clipboardWriteText.mockClear();
  clipboardWriteText.mockResolvedValue(undefined);
});

async function clickWhenReady(name: string) {
  const button = await screen.findByRole("button", { name });
  await waitFor(() => expect(button).toBeEnabled());
  await userEvent.click(button);
}

describe("VoicePromptButton", () => {
  it("copies a prompt with every lecture when none are ticked", async () => {
    renderWithProviders(<VoicePromptButton root={ROOT} course="cell-biology" digests={DIGESTS} ticked={[]} />, {
      fixtures,
      minimal: true,
    });
    await clickWhenReady("Copy a voice prompt for this class");
    const prompt = clipboardWriteText.mock.calls[0]![0] as string;
    expect(prompt).toContain("Lectures (2):\n1. Cell theory\n2. Apoptosis");
    expect(prompt).toContain("All life is cells.");
    expect(prompt).toContain("Programmed death.");
  });

  it("copies only the ticked lectures", async () => {
    renderWithProviders(
      <VoicePromptButton root={ROOT} course="cell-biology" digests={DIGESTS} ticked={[DIGESTS[1]!.path]} />,
      { fixtures, minimal: true },
    );
    await clickWhenReady("Copy a voice prompt for 1 ticked lecture");
    const prompt = clipboardWriteText.mock.calls[0]![0] as string;
    expect(prompt).toContain("Lectures (1):\n1. Apoptosis");
    expect(prompt).not.toContain("All life is cells.");
  });

  it("is hidden when the class has no digests", () => {
    renderWithProviders(<VoicePromptButton root={ROOT} course="cell-biology" digests={[]} ticked={[]} />, {
      fixtures,
      minimal: true,
    });
    expect(screen.queryByRole("button", { name: /voice prompt/i })).not.toBeInTheDocument();
  });
});
