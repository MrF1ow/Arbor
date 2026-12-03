import { mockIPC } from "@tauri-apps/api/mocks";
import { act, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { AppUpdateSettingsGroup } from "~/components/settings/app-update-settings-group";
import { INITIAL_APP_UPDATE_STATE } from "~/domain/app-update";
import { useAppUpdateStore } from "~/stores/app-update-store";
import { emitToChannel, parseMockChannelId } from "~/test/emit-to-channel";
import { clearTauriMocks } from "~/test/mock-ipc";

vi.mock("sonner", () => ({ toast: { error: vi.fn(), success: vi.fn() } }));

type Call = { cmd: string; args: Record<string, unknown> };

function mockUpdater(overrides: Partial<Record<string, (args: Record<string, unknown>) => unknown>> = {}) {
  const calls: Call[] = [];
  mockIPC((cmd, args) => {
    const a = (args ?? {}) as Record<string, unknown>;
    calls.push({ cmd, args: a });
    const override = overrides[cmd];
    if (override) {
      return override(a);
    }
    switch (cmd) {
      case "app_update_status":
        return { currentVersion: "0.7.0", disabledReason: null };
      case "app_update_check":
        return { version: "0.7.1", notes: "Faster digests.", date: null };
      default:
        return null;
    }
  });
  return calls;
}

describe("AppUpdateSettingsGroup", () => {
  beforeEach(() => {
    useAppUpdateStore.setState(INITIAL_APP_UPDATE_STATE);
  });
  afterEach(() => {
    clearTauriMocks();
  });

  it("checks, downloads with progress, then restarts", async () => {
    const user = userEvent.setup();
    let channelId: number | null = null;
    const calls = mockUpdater({
      app_update_download: (args) => {
        channelId = parseMockChannelId(args.onProgress);
        return null;
      },
    });
    await act(() => useAppUpdateStore.getState().loadStatus());
    render(<AppUpdateSettingsGroup />);
    expect(screen.getByText("Version 0.7.0")).toBeInTheDocument();

    await user.click(screen.getByTestId("app-update-check"));
    expect(await screen.findByText("Arbor 0.7.1 is available.")).toBeInTheDocument();
    expect(screen.getByText("Faster digests.")).toBeInTheDocument();

    await user.click(screen.getByTestId("app-update-download"));
    await waitFor(() => expect(channelId).not.toBeNull());
    act(() => emitToChannel(channelId!, { downloaded: 10, total: 20 }, 0));
    await user.click(await screen.findByTestId("app-update-install"));
    expect(calls.map((c) => c.cmd)).toEqual([
      "app_update_status",
      "app_update_check",
      "app_update_download",
      "app_update_install",
    ]);
  });

  it("keeps the download and shows why a restart was refused", async () => {
    const user = userEvent.setup();
    mockUpdater({
      app_update_install: () => {
        throw "1 job is still running or waiting. Restart when they finish, or cancel them.";
      },
    });
    useAppUpdateStore.setState({
      ...INITIAL_APP_UPDATE_STATE,
      currentVersion: "0.7.0",
      phase: "downloaded",
      update: { version: "0.7.1", notes: null, date: null },
    });
    render(<AppUpdateSettingsGroup />);
    await user.click(screen.getByTestId("app-update-install"));
    expect(await screen.findByRole("alert")).toHaveTextContent("1 job is still running");
    expect(screen.getByTestId("app-update-install")).toBeEnabled();
  });

  it("explains why a build can't update and disables the check", async () => {
    mockUpdater({
      app_update_status: () => ({ currentVersion: "0.7.0", disabledReason: "Updates are off in development builds." }),
    });
    await act(() => useAppUpdateStore.getState().loadStatus());
    render(<AppUpdateSettingsGroup />);
    expect(screen.getByText("Updates are off in development builds.")).toBeInTheDocument();
    expect(screen.getByTestId("app-update-check")).toBeDisabled();
  });
});
