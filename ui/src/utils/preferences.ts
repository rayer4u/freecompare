import type { ThreeWayHunk, TwoWayHunk, ViewportRowDto } from "../types.ts";

export const DEFAULT_FOLDER_EXCLUDE_GLOBS = [
  ".git",
  "node_modules",
  "target",
  ".DS_Store",
] as const;

export function parseGlobsInput(raw: string): string[] {
  return raw
    .split(/[,;\n]/)
    .map((s) => s.trim())
    .filter(Boolean);
}

/**
 * Merges user preference exclude globs with CLI `-filters` arguments.
 * Preserves an explicitly empty `prefsGlobs` array (`[]`), only falling back to
 * `DEFAULT_FOLDER_EXCLUDE_GLOBS` when `prefsGlobs` is null/undefined.
 */
export function mergeFolderExcludeGlobs(
  prefsGlobs?: readonly string[] | null,
  cliFilters?: readonly string[] | null
): string[] {
  const base =
    prefsGlobs !== undefined && prefsGlobs !== null
      ? prefsGlobs
      : DEFAULT_FOLDER_EXCLUDE_GLOBS;

  const result: string[] = [];
  const seen = new Set<string>();

  const pushUnique = (pat: string) => {
    const trimmed = pat.trim();
    if (!trimmed || seen.has(trimmed)) return;
    seen.add(trimmed);
    result.push(trimmed);
  };

  for (const g of base) {
    pushUnique(g);
  }

  if (cliFilters) {
    for (const raw of cliFilters) {
      let pat = raw.trim();
      if (!pat || pat.startsWith("+")) continue;
      if (pat.startsWith("-")) {
        pat = pat.slice(1).trim();
      }
      pat = pat.replace(/[/\\]+$/, "");
      pushUnique(pat);
    }
  }

  return result;
}

export interface HunkNavResult {
  nextIdx: number;
  boundary: "first" | "last" | null;
}

/**
 * Computes the next hunk index respecting `wrapAround` navigation boundaries.
 */
export function computeNextHunkIndex(
  currentIdx: number,
  totalHunks: number,
  delta: number,
  wrapAround: boolean
): HunkNavResult {
  if (totalHunks <= 0) {
    return { nextIdx: 0, boundary: null };
  }
  const clampedCur = Math.max(0, Math.min(currentIdx, totalHunks - 1));
  if (delta === 0) {
    return { nextIdx: clampedCur, boundary: null };
  }

  if (wrapAround) {
    const wrapped = (((clampedCur + delta) % totalHunks) + totalHunks) % totalHunks;
    return { nextIdx: wrapped, boundary: null };
  }

  const candidate = clampedCur + delta;
  if (candidate < 0) {
    return { nextIdx: 0, boundary: "first" };
  }
  if (candidate >= totalHunks) {
    return { nextIdx: totalHunks - 1, boundary: "last" };
  }
  return { nextIdx: candidate, boundary: null };
}

/**
 * Computes the next or previous hunk index anchored on the currently selected row.
 * - When `selectedRow` belongs to a hunk (`hunk_id !== null`), steps from that hunk.
 * - When `selectedRow` is an `equal` row, steps to the first hunk after (`delta > 0`)
 *   or last hunk before (`delta < 0`) `selectedRow.virtual_idx`.
 * - Falls back to `fallbackHunkIdx` when `selectedRow` is null or `delta === 0`.
 */
export function computeNextHunkIndexFromRow(
  hunks: readonly Pick<TwoWayHunk, "id" | "virtual_start" | "virtual_end">[],
  selectedRow: Pick<ViewportRowDto, "virtual_idx" | "hunk_id"> | null,
  fallbackHunkIdx: number,
  delta: number,
  wrapAround: boolean
): HunkNavResult {
  if (hunks.length === 0) {
    return { nextIdx: 0, boundary: null };
  }
  if (delta === 0 || !selectedRow) {
    return computeNextHunkIndex(fallbackHunkIdx, hunks.length, delta, wrapAround);
  }
  if (selectedRow.hunk_id !== null) {
    const curIdx = hunks.findIndex((h) => h.id === selectedRow.hunk_id);
    if (curIdx >= 0) {
      return computeNextHunkIndex(curIdx, hunks.length, delta, wrapAround);
    }
  }

  const rowIdx = selectedRow.virtual_idx;
  if (delta > 0) {
    for (let i = 0; i < hunks.length; i++) {
      if (hunks[i].virtual_start > rowIdx) {
        return { nextIdx: i, boundary: null };
      }
    }
    return wrapAround
      ? { nextIdx: 0, boundary: null }
      : { nextIdx: hunks.length - 1, boundary: "last" };
  }

  for (let i = hunks.length - 1; i >= 0; i--) {
    if (hunks[i].virtual_end <= rowIdx) {
      return { nextIdx: i, boundary: null };
    }
  }
  return wrapAround
    ? { nextIdx: hunks.length - 1, boundary: null }
    : { nextIdx: 0, boundary: "first" };
}

export interface ThreeWayNavResult {
  targetHunk: ThreeWayHunk | null;
  boundary: "first" | "last" | null;
}

/**
 * Selects the next or previous 3-way hunk for navigation.
 * Prioritizes unresolved/conflict hunks when any conflict exists; otherwise navigates all hunks.
 * When `selectedRowIdx` is provided and `delta !== 0`, anchors navigation on that row.
 */
export function computeThreeWayNavTarget(
  hunks: readonly ThreeWayHunk[],
  activeHunkId: number | null,
  delta: number,
  wrapAround = true,
  selectedRowIdx: number | null = null
): ThreeWayNavResult {
  if (hunks.length === 0) {
    return { targetHunk: null, boundary: null };
  }
  const conflicts = hunks.filter((h) => h.status === "conflict");
  const navList = conflicts.length > 0 ? conflicts : hunks;

  if (selectedRowIdx !== null && delta !== 0) {
    const insideIdx = navList.findIndex(
      (h) => h.virtual_start <= selectedRowIdx && selectedRowIdx < h.virtual_end
    );
    if (insideIdx >= 0) {
      const { nextIdx, boundary } = computeNextHunkIndex(
        insideIdx,
        navList.length,
        delta,
        wrapAround
      );
      return { targetHunk: navList[nextIdx], boundary };
    }
    if (delta > 0) {
      for (let i = 0; i < navList.length; i++) {
        if (navList[i].virtual_start > selectedRowIdx) {
          return { targetHunk: navList[i], boundary: null };
        }
      }
      return wrapAround
        ? { targetHunk: navList[0], boundary: null }
        : { targetHunk: navList[navList.length - 1], boundary: "last" };
    }
    for (let i = navList.length - 1; i >= 0; i--) {
      if (navList[i].virtual_end <= selectedRowIdx) {
        return { targetHunk: navList[i], boundary: null };
      }
    }
    return wrapAround
      ? { targetHunk: navList[navList.length - 1], boundary: null }
      : { targetHunk: navList[0], boundary: "first" };
  }

  const curIdx = activeHunkId === null
    ? -1
    : navList.findIndex((h) => h.id === activeHunkId);

  if (curIdx === -1) {
    if (delta >= 0) {
      return { targetHunk: navList[0], boundary: null };
    }
    return {
      targetHunk: wrapAround ? navList[navList.length - 1] : navList[0],
      boundary: null,
    };
  }

  const { nextIdx, boundary } = computeNextHunkIndex(
    curIdx,
    navList.length,
    delta,
    wrapAround
  );
  return { targetHunk: navList[nextIdx], boundary };
}

/**
 * Formats line text with optional visible whitespace glyphs and configurable tab width.
 */
export function formatGlyphText(
  text: string,
  showGlyphs?: boolean,
  tabWidth = 4
): string {
  if (!showGlyphs) return text;
  const width = Math.max(1, Math.min(16, Math.floor(tabWidth) || 4));
  const tabReplacement = "→" + " ".repeat(width - 1);
  return text.replace(/ /g, "·").replace(/\t/g, tabReplacement);
}

/**
 * Returns true if a modal, context menu, or dropdown menu is currently open
 * and must consume Escape before the global App shortcut can exit/approve.
 */
export function shouldBlockGlobalEscape(opts: {
  showSettings?: boolean;
  showAbout?: boolean;
  doc?: Pick<Document, "querySelector"> | null;
}): boolean {
  if (opts.showSettings || opts.showAbout) {
    return true;
  }
  if (opts.doc) {
    const openOverlay = opts.doc.querySelector(
      ".modal-backdrop, .app-context-menu, .folder-context-menu, .app-dropdown-menu, .inline-search-bar"
    );
    if (openOverlay) {
      return true;
    }
  }
  return false;
}
