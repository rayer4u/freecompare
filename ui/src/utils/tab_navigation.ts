import type { WorkspaceTab } from "../types";

/**
 * Resolves which parent tab should be activated when closing the active tab via Esc / Ctrl+W.
 * Returns the parent tab ID if the active tab is a child tab (e.g. a file diff or submodule
 * folder diff opened from a parent folder tab), or `null` if closing should exit the app.
 */
export function resolveParentTabOnClose(
  tabs: readonly WorkspaceTab[],
  activeTab: WorkspaceTab | undefined
): string | null {
  if (!activeTab) return null;
  if (activeTab.parentTabId) {
    const parent = tabs.find((t) => t.id === activeTab.parentTabId);
    if (parent) return parent.id;
  }
  const folderTab = tabs.find((t) => t.kind === "folder");
  if (activeTab.kind === "two_way" && folderTab && tabs.length > 2) {
    return folderTab.id;
  }
  return null;
}

export interface FileScrollSnapshot {
  scrollTop: number;
  activeHunkIdx: number;
  selectedRowIdx?: number | null;
}

export function buildFileScrollKey(leftPath: string, rightPath: string): string {
  return `${leftPath.trim()}\0${rightPath.trim()}`;
}

export function resolveSiblingScrollTarget(
  memory: ReadonlyMap<string, FileScrollSnapshot>,
  leftPath: string,
  rightPath: string,
  firstHunkVirtualStart: number | null
):
  | {
      mode: "restore";
      scrollTop: number;
      activeHunkIdx: number;
      selectedRowIdx: number | null;
    }
  | { mode: "jump_row"; row: number } {
  const saved = memory.get(buildFileScrollKey(leftPath, rightPath));
  if (saved) {
    return {
      mode: "restore",
      scrollTop: saved.scrollTop,
      activeHunkIdx: saved.activeHunkIdx,
      selectedRowIdx: saved.selectedRowIdx ?? null,
    };
  }
  return {
    mode: "jump_row",
    row: firstHunkVirtualStart ?? 0,
  };
}
