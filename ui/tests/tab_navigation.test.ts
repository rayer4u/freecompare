import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import {
  buildFileScrollKey,
  type FileScrollSnapshot,
  resolveParentTabOnClose,
  resolveSiblingScrollTarget,
} from "../src/utils/tab_navigation.ts";
import type { WorkspaceTab } from "../src/types.ts";

test("resolveParentTabOnClose pops nested submodule and file tabs back to parent", () => {
  const tabs: WorkspaceTab[] = [
    { id: "tab-home", title: "Home", kind: "home" },
    { id: "tab-root", title: "Root", kind: "folder" },
    {
      id: "tab-sub1",
      title: "Sub1",
      kind: "folder",
      parentTabId: "tab-root",
      repoRootHint: "/repo/sub1",
    },
    {
      id: "tab-file",
      title: "lib.rs",
      kind: "two_way",
      parentTabId: "tab-sub1",
    },
  ];

  // Closing file diff inside submodule returns to submodule folder tab
  assert.equal(resolveParentTabOnClose(tabs, tabs[3]), "tab-sub1");
  // Closing submodule folder tab returns to root folder tab
  assert.equal(resolveParentTabOnClose(tabs, tabs[2]), "tab-root");
  // Closing root folder tab exits (returns null)
  assert.equal(resolveParentTabOnClose(tabs, tabs[1]), null);
});

test("resolveParentTabOnClose falls back to first folder tab for legacy two_way tabs", () => {
  const tabs: WorkspaceTab[] = [
    { id: "tab-home", title: "Home", kind: "home" },
    { id: "tab-root", title: "Root", kind: "folder" },
    { id: "tab-file", title: "main.rs", kind: "two_way" },
  ];

  assert.equal(resolveParentTabOnClose(tabs, tabs[2]), "tab-root");
});

test("resolveSiblingScrollTarget jumps to first diff on first visit and restores scrollTop on revisit", () => {
  const memory = new Map<string, FileScrollSnapshot>();

  // First visit to file A: jumps to first hunk
  const firstVisit = resolveSiblingScrollTarget(memory, "/l/a.rs", "/r/a.rs", 42);
  assert.deepEqual(firstVisit, { mode: "jump_row", row: 42 });

  // User scrolls in file A and switches away
  memory.set(buildFileScrollKey("/l/a.rs", "/r/a.rs"), {
    scrollTop: 840,
    activeHunkIdx: 3,
    selectedRowIdx: 17,
  });

  // First visit to file B (no hunks): jumps to row 0
  const fileB = resolveSiblingScrollTarget(memory, "/l/b.rs", "/r/b.rs", null);
  assert.deepEqual(fileB, { mode: "jump_row", row: 0 });

  // Switching back to file A: restores saved scrollTop, activeHunkIdx, and selectedRowIdx
  const revisitA = resolveSiblingScrollTarget(memory, "/l/a.rs", "/r/a.rs", 42);
  assert.deepEqual(revisitA, {
    mode: "restore",
    scrollTop: 840,
    activeHunkIdx: 3,
    selectedRowIdx: 17,
  });

  const viewportSrc = fs.readFileSync(
    path.resolve(import.meta.dirname, "../src/engine/VirtualDiffViewport.tsx"),
    "utf8"
  );
  assert.doesNotMatch(viewportSrc, /behavior:\s*"smooth"/);
  assert.match(viewportSrc, /scrollContainerRef\.scrollTop = targetTop;/);
  assert.match(viewportSrc, /props\.restoreScrollTop/);
});
