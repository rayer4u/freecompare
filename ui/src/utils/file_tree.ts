import type { SiblingDiffFileItem } from "../types";

export interface FileTreeDirNode {
  kind: "dir";
  name: string;
  path: string;
  children: FileTreeNode[];
  fileCount: number;
}

export interface FileTreeFileNode {
  kind: "file";
  name: string;
  path: string;
  item: SiblingDiffFileItem;
  siblingIndex: number;
}

export type FileTreeNode = FileTreeDirNode | FileTreeFileNode;

export type FlatFileTreeRow =
  | {
      kind: "dir";
      depth: number;
      name: string;
      path: string;
      fileCount: number;
      collapsed: boolean;
    }
  | {
      kind: "file";
      depth: number;
      name: string;
      path: string;
      item: SiblingDiffFileItem;
      siblingIndex: number;
    };

interface MutableDirNode {
  name: string;
  path: string;
  dirs: Map<string, MutableDirNode>;
  files: FileTreeFileNode[];
}

function compactDirNode(node: FileTreeDirNode): FileTreeDirNode {
  let cur: FileTreeDirNode = {
    ...node,
    children: node.children.map((c) => (c.kind === "dir" ? compactDirNode(c) : c)),
  };
  while (cur.children.length === 1 && cur.children[0].kind === "dir") {
    const onlyChild = cur.children[0];
    cur = {
      kind: "dir",
      name: `${cur.name}/${onlyChild.name}`,
      path: onlyChild.path,
      children: onlyChild.children,
      fileCount: onlyChild.fileCount,
    };
  }
  return cur;
}

function finalizeDirNode(node: MutableDirNode): FileTreeDirNode {
  const childDirs = Array.from(node.dirs.values())
    .map((d) => compactDirNode(finalizeDirNode(d)))
    .sort((a, b) => a.name.localeCompare(b.name));
  const childFiles = [...node.files].sort((a, b) => a.name.localeCompare(b.name));
  const fileCount =
    childFiles.length + childDirs.reduce((sum, d) => sum + d.fileCount, 0);
  return {
    kind: "dir",
    name: node.name,
    path: node.path,
    children: [...childDirs, ...childFiles],
    fileCount,
  };
}

/**
 * Builds a sorted directory-first tree from a flat list of `SiblingDiffFileItem`s.
 */
export function buildSiblingFileTree(
  items: readonly SiblingDiffFileItem[]
): FileTreeNode[] {
  const root: MutableDirNode = {
    name: "",
    path: "",
    dirs: new Map(),
    files: [],
  };

  items.forEach((item, siblingIndex) => {
    const normalized = item.relativePath.replace(/\\/g, "/").replace(/^\/+/, "");
    const parts = normalized.split("/").filter(Boolean);
    if (parts.length === 0) return;

    let cur = root;
    for (let i = 0; i < parts.length - 1; i++) {
      const seg = parts[i];
      const nextPath = cur.path ? `${cur.path}/${seg}` : seg;
      let next = cur.dirs.get(seg);
      if (!next) {
        next = { name: seg, path: nextPath, dirs: new Map(), files: [] };
        cur.dirs.set(seg, next);
      }
      cur = next;
    }

    const fileName = parts[parts.length - 1];
    cur.files.push({
      kind: "file",
      name: fileName,
      path: normalized,
      item,
      siblingIndex,
    });
  });

  const finalizedRoot = finalizeDirNode(root);
  return finalizedRoot.children;
}

/**
 * Flattens visible tree nodes according to `collapsedDirs`.
 */
export function flattenVisibleFileTree(
  nodes: readonly FileTreeNode[],
  collapsedDirs: ReadonlySet<string>,
  depth = 0
): FlatFileTreeRow[] {
  const rows: FlatFileTreeRow[] = [];
  for (const node of nodes) {
    if (node.kind === "dir") {
      const collapsed = collapsedDirs.has(node.path);
      rows.push({
        kind: "dir",
        depth,
        name: node.name,
        path: node.path,
        fileCount: node.fileCount,
        collapsed,
      });
      if (!collapsed) {
        rows.push(...flattenVisibleFileTree(node.children, collapsedDirs, depth + 1));
      }
    } else {
      rows.push({
        kind: "file",
        depth,
        name: node.name,
        path: node.path,
        item: node.item,
        siblingIndex: node.siblingIndex,
      });
    }
  }
  return rows;
}

/**
 * Returns all ancestor directory paths for a given relative file path.
 */
export function getAncestorDirPaths(relativePath: string): string[] {
  const parts = relativePath.replace(/\\/g, "/").split("/").filter(Boolean);
  const ancestors: string[] = [];
  for (let i = 0; i < parts.length - 1; i++) {
    ancestors.push(parts.slice(0, i + 1).join("/"));
  }
  return ancestors;
}
