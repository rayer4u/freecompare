import assert from "node:assert/strict";
import test from "node:test";
import {
  buildSiblingFileTree,
  flattenVisibleFileTree,
  getAncestorDirPaths,
} from "../src/utils/file_tree.ts";
import type { SiblingDiffFileItem } from "../src/types.ts";

test("buildSiblingFileTree groups nested paths into directory-first tree and preserves siblingIndex", () => {
  const items: SiblingDiffFileItem[] = [
    { relativePath: "README.md", leftFullPath: "/l/README.md", rightFullPath: "/r/README.md", status: "modified" },
    { relativePath: "file/src/main.rs", leftFullPath: "/l/1", rightFullPath: "/r/1", status: "modified" },
    { relativePath: "file/Cargo.toml", leftFullPath: "/l/2", rightFullPath: "/r/2", status: "modified" },
    { relativePath: "tenant/pom.xml", leftFullPath: "", rightFullPath: "/r/3", status: "right_only" },
  ];

  const tree = buildSiblingFileTree(items);
  // Folders first (file, tenant), then root files (README.md); single-child chains are compacted
  assert.deepEqual(
    tree.map((n) => `${n.kind}:${n.name}`),
    ["dir:file", "dir:tenant", "file:README.md"]
  );

  // Expanded flatten shows compacted single-child folder `file/src`? No, `file` has both `src` and `Cargo.toml`
  const expanded = flattenVisibleFileTree(tree, new Set());
  assert.deepEqual(
    expanded.map((r) => `${"  ".repeat(r.depth)}${r.kind}:${r.name}`),
    [
      "dir:file",
      "  dir:src",
      "    file:main.rs",
      "  file:Cargo.toml",
      "dir:tenant",
      "  file:pom.xml",
      "file:README.md",
    ]
  );

  // Test deep single-child chain compaction (Java-style package hierarchy)
  const javaItems: SiblingDiffFileItem[] = [
    { relativePath: "file/learn/src/main/java/com/app/A.java", leftFullPath: "/l/A", rightFullPath: "/r/A", status: "modified" },
    { relativePath: "file/learn/src/main/java/com/app/util/B.java", leftFullPath: "/l/B", rightFullPath: "/r/B", status: "modified" },
    { relativePath: "file/learn/src/test/java/com/app/C.java", leftFullPath: "/l/C", rightFullPath: "/r/C", status: "modified" },
  ];
  const javaTree = buildSiblingFileTree(javaItems);
  const javaFlat = flattenVisibleFileTree(javaTree, new Set());
  assert.deepEqual(
    javaFlat.map((r) => `${"  ".repeat(r.depth)}${r.kind}:${r.name}`),
    [
      "dir:file/learn/src",
      "  dir:main/java/com/app",
      "    dir:util",
      "      file:B.java",
      "    file:A.java",
      "  dir:test/java/com/app",
      "    file:C.java",
    ]
  );

  // Verify original siblingIndex is preserved on leaf nodes
  const mainRow = expanded.find((r) => r.kind === "file" && r.name === "main.rs");
  assert.equal(mainRow?.kind, "file");
  if (mainRow?.kind === "file") {
    assert.equal(mainRow.siblingIndex, 1);
  }

  // Collapsing `file` hides `src`, `main.rs`, and `Cargo.toml`
  const collapsed = flattenVisibleFileTree(tree, new Set(["file"]));
  assert.deepEqual(
    collapsed.map((r) => `${r.kind}:${r.name}`),
    ["dir:file", "dir:tenant", "file:pom.xml", "file:README.md"]
  );
});

test("getAncestorDirPaths returns all ancestor directory paths", () => {
  assert.deepEqual(getAncestorDirPaths("file/src/main.rs"), ["file", "file/src"]);
  assert.deepEqual(getAncestorDirPaths("README.md"), []);
});
