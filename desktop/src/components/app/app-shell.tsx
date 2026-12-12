import { Outlet } from "@tanstack/react-router";
import { lazy, Suspense, useEffect, useState } from "react";

import { AppSidebar } from "~/components/app/app-sidebar";
import { useAppUpdatePoller } from "~/components/app/app-update";
import { JobFailureToast } from "~/components/app/job-failure-toast";
import { SyncConflictBanner } from "~/components/app/sync-conflict-banner";
import { ShellContextProvider } from "~/components/app/shell-context";
import { TopBar } from "~/components/app/top-bar";
import { SidebarInset, SidebarProvider } from "~/components/ui/sidebar";
import { useGlobalShortcuts } from "~/hooks/use-global-shortcuts";
import { useIsMobile } from "~/hooks/use-mobile";
import { pickActiveRoot } from "~/lib/knowledge-root";
import { useSettings } from "~/lib/queries/settings";
import { useEffectiveSidebarOpen, useUiStore } from "~/stores/ui-store";

const LogDrawer = lazy(() =>
  import("~/components/app/log-drawer").then((m) => ({ default: m.LogDrawer })),
);

const SearchPalette = lazy(() =>
  import("~/components/app/search-palette").then((m) => ({
    default: m.SearchPalette,
  })),
);

const UpdateReviewDialog = lazy(() =>
  import("~/components/app/update-review-dialog").then((m) => ({
    default: m.UpdateReviewDialog,
  })),
);

const ImportClashDialog = lazy(() =>
  import("~/components/workspace/import-clash-dialog").then((m) => ({
    default: m.ImportClashDialog,
  })),
);

const SyncConflictDialogHost = lazy(() =>
  import("~/components/settings/sync-conflict-dialog").then((m) => ({
    default: m.SyncConflictDialogHost,
  })),
);

export function AppShell() {
  const settings = useSettings();
  const activeRoot = pickActiveRoot(settings.data);
  const isMobile = useIsMobile();
  const [mobileSidebarOpen, setMobileSidebarOpen] = useState(false);
  const desktopSidebarOpen = useEffectiveSidebarOpen();
  const setSidebarOpen = useUiStore((s) => s.setSidebarOpen);
  const markSidebarTouched = useUiStore((s) => s.markSidebarTouched);
  const [searchOpen, setSearchOpen] = useState(false);
  const [searchMounted, setSearchMounted] = useState(false);

  const sidebarOpen = isMobile ? mobileSidebarOpen : desktopSidebarOpen;

  useEffect(() => {
    if (!isMobile) {
      // Clear overlay state when leaving the mobile breakpoint so narrowing again does not reopen it.
      // eslint-disable-next-line react-hooks/set-state-in-effect -- mobile overlay is not persisted desktop sidebar state
      setMobileSidebarOpen(false);
    }
  }, [isMobile]);

  useAppUpdatePoller();

  useGlobalShortcuts({
    onSearch: () => {
      setSearchMounted(true);
      setSearchOpen((open) => !open);
    },
  });

  const onSidebarOpenChange = (open: boolean) => {
    if (isMobile) {
      setMobileSidebarOpen(open);
      return;
    }
    markSidebarTouched();
    setSidebarOpen(open);
  };

  const onSearchOpenChange = (open: boolean) => {
    if (open) {
      setSearchMounted(true);
    }
    setSearchOpen(open);
  };

  return (
    <SidebarProvider
      contained
      open={sidebarOpen}
      onOpenChange={onSidebarOpenChange}
      className="h-svh min-h-0 flex-col overflow-hidden"
    >
      <TopBar onOpenSearch={() => onSearchOpenChange(true)} />
      <div className="relative flex min-h-0 flex-1">
        <AppSidebar />
        <SidebarInset className="flex min-h-0 min-w-0 flex-1 flex-col">
          <div className="relative flex min-h-0 flex-1 flex-col">
            <SyncConflictBanner />
            <ShellContextProvider value={{ onOpenSearch: () => onSearchOpenChange(true) }}>
              <Outlet />
            </ShellContextProvider>
            <Suspense fallback={null}>
              <LogDrawer />
            </Suspense>
            <Suspense fallback={null}>
              <UpdateReviewDialog />
            </Suspense>
            <Suspense fallback={null}>
              <ImportClashDialog />
            </Suspense>
            <Suspense fallback={null}>
              <SyncConflictDialogHost />
            </Suspense>
          </div>
        </SidebarInset>
      </div>
      {searchMounted ? (
        <Suspense fallback={null}>
          <SearchPalette
            open={searchOpen}
            onOpenChange={onSearchOpenChange}
            rootKey={activeRoot ?? ""}
          />
        </Suspense>
      ) : null}
      <JobFailureToast />
    </SidebarProvider>
  );
}
