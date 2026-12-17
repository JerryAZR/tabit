/**
 * Shared wire-tree mechanics and the native:tree_select interaction view.
 *
 * `FoldableTree` owns what both tree consumers need: the visible-row walk
 * under frontend-local folding (all groups start expanded), cursor movement,
 * ← collapse/parent and → expand/child, and row formatting. Selection stays
 * with the caller: `TreeSelectView` owns the leaf-selection set (groups are
 * ranges and derived tri-state rows, never independently selectable entities)
 * and the select card's `display` region is read-only (no marks).
 *
 * `TreeSelectView`: ↑/↓ move through visible rows (wrapping), ← collapses or
 * walks to the parent, → expands or walks to the first child, space toggles
 * the whole subtree (including hidden descendants), and enter submits
 * maximally compressed selected ranges.
 */

import { getKeybindings, truncateToWidth, visibleWidth, type Component } from "@earendil-works/pi-tui";

import { dim } from "../theme.ts";
import type { TreeNode } from "../mode.ts";

export const TREE_SELECT_VIEWPORT_ROWS = 12;

/** Node text is one physical row; embedded newlines become spaces so the
 *  bounded viewport's row count and terminal-line count cannot diverge. */
const singleLine = (text: string): string => text.replace(/\r\n|\r|\n/g, " ");

export interface TreeSelectViewOptions {
	title: string;
	detail?: string | undefined;
	roots: TreeNode[];
	selected: string[];
	streamLabel?: string | undefined;
}

type GroupState = "selected" | "indeterminate" | "unselected";

export interface TreeRow {
	node: TreeNode;
	parent: string | undefined;
	/** Whether each ancestor has a following sibling, root first. */
	ancestorHasNext: boolean[];
	isLast: boolean;
}

/** Frontend-local folding state, row cursor, and viewport for a wire tree.
 *  Groups start expanded. Navigation is parameterized (`wrap`) so tree_select
 *  can wrap while the select card's single cursor clamps at the ends. */
export class FoldableTree {
	readonly #roots: TreeNode[];
	readonly #expanded = new Set<string>();
	#cursor = 0;
	#viewportStart = 0;

	constructor(roots: TreeNode[], collapsed: readonly string[] = []) {
		this.#roots = roots;
		const folded = new Set(collapsed);
		const expand = (nodes: TreeNode[]): void => {
			for (const node of nodes) {
				if (node.kind === "group") {
					if (!folded.has(node.id)) this.#expanded.add(node.id);
					expand(node.children);
				}
			}
		};
		expand(roots);
	}

	get cursor(): number {
		return this.#cursor;
	}

	set cursor(index: number) {
		this.#cursor = index;
	}

	get viewportStart(): number {
		return this.#viewportStart;
	}

	clamp(rows: TreeRow[]): void {
		this.#cursor = Math.min(this.#cursor, Math.max(0, rows.length - 1));
	}

	visibleRows(): TreeRow[] {
		const rows: TreeRow[] = [];
		const walk = (nodes: TreeNode[], parent: string | undefined, ancestors: boolean[]): void => {
			for (const [index, node] of nodes.entries()) {
				const isLast = index === nodes.length - 1;
				rows.push({ node, parent, ancestorHasNext: ancestors, isLast });
				if (node.kind === "group" && this.#expanded.has(node.id)) {
					walk(node.children, node.id, [...ancestors, !isLast]);
				}
			}
		};
		walk(this.#roots, undefined, []);
		return rows;
	}

	moveUp(rows: TreeRow[], wrap: boolean): void {
		if (rows.length === 0) return;
		this.clamp(rows);
		if (this.#cursor === 0) {
			if (wrap) this.#cursor = rows.length - 1;
		} else {
			this.#cursor -= 1;
		}
		this.keepCursorVisible(rows.length);
	}

	moveDown(rows: TreeRow[], wrap: boolean): void {
		if (rows.length === 0) return;
		this.clamp(rows);
		if (this.#cursor === rows.length - 1) {
			if (wrap) this.#cursor = 0;
		} else {
			this.#cursor += 1;
		}
		this.keepCursorVisible(rows.length);
	}

	/** ←: fold an expanded group at the cursor, else walk to its parent. */
	collapseOrParent(rows: TreeRow[]): void {
		const row = rows[this.#cursor];
		if (row === undefined) return;
		if (row.node.kind === "group" && this.#expanded.has(row.node.id)) {
			this.#expanded.delete(row.node.id);
		} else if (row.parent !== undefined) {
			const parent = rows.findIndex(candidate => candidate.node.id === row.parent);
			if (parent >= 0) this.#cursor = parent;
		}
		const next = this.visibleRows();
		this.clamp(next);
		this.keepCursorVisible(next.length);
	}

	/** →: unfold a collapsed group at the cursor, else walk to its first child. */
	expandOrChild(rows: TreeRow[]): void {
		const row = rows[this.#cursor];
		if (row === undefined) return;
		if (row.node.kind === "group") {
			if (!this.#expanded.has(row.node.id)) this.#expanded.add(row.node.id);
			else if (this.#cursor + 1 < rows.length) this.#cursor += 1;
		}
		const next = this.visibleRows();
		this.clamp(next);
		this.keepCursorVisible(next.length);
	}

	/** Toggle the fold state of the group at the cursor (leaf is a no-op). */
	toggleFold(rows: TreeRow[]): void {
		const row = rows[this.#cursor];
		if (row === undefined || row.node.kind !== "group") return;
		if (this.#expanded.has(row.node.id)) this.#expanded.delete(row.node.id);
		else this.#expanded.add(row.node.id);
		const next = this.visibleRows();
		this.clamp(next);
		this.keepCursorVisible(next.length);
	}

	keepCursorVisible(rowCount: number): void {
		this.#viewportStart = Math.min(this.#viewportStart, Math.max(0, rowCount - TREE_SELECT_VIEWPORT_ROWS));
		if (this.#cursor < this.#viewportStart) this.#viewportStart = this.#cursor;
		else if (this.#cursor >= this.#viewportStart + TREE_SELECT_VIEWPORT_ROWS) {
			this.#viewportStart = this.#cursor - TREE_SELECT_VIEWPORT_ROWS + 1;
		}
	}

	/** One formatted row. `mark` is the caller's optional selection mark
	 *  (`[×]`/`[~]`/`[ ]`); the read-only display passes none. */
	formatRow(row: TreeRow, cursor: boolean, mark: string | undefined, width: number): string {
		const prefix = row.ancestorHasNext
			.slice(1)
			.map(hasNext => (hasNext ? "│  " : "   "))
			.join("") + (row.ancestorHasNext.length > 0 ? `${row.isLast ? "└" : "├"}─ ` : "");
		const markPart = mark === undefined ? "" : `${mark} `;
		const expansion = row.node.kind === "group" ? (this.#expanded.has(row.node.id) ? "▾ " : "▸ ") : "  ";
		const label = singleLine(row.node.label);
		const detail = row.node.detail === undefined ? "" : dim(` — ${singleLine(row.node.detail)}`);
		return truncateToWidth(` ${cursor ? "❯ " : "  "}${dim(prefix)}${markPart}${expansion}${label}${detail}`, width);
	}
}

/** Render a foldable tree as a boxed, bounded viewport panel separate from
 *  the card's body and answer controls. `showCursor` says whether the tree
 *  region holds the card cursor; the viewport follows the cursor only then
 *  (otherwise it keeps its last position). */
export function renderBoxedTree(tree: FoldableTree, width: number, showCursor: boolean): string[] {
	const rows = tree.visibleRows();
	tree.clamp(rows);
	if (showCursor) tree.keepCursorVisible(rows.length);
	const innerWidth = Math.max(1, width - 4);
	const lines: string[] = [dim(`┌${"─".repeat(Math.max(0, width - 2))}┐`)];
	const start = tree.viewportStart;
	const end = Math.min(start + TREE_SELECT_VIEWPORT_ROWS, rows.length);
	for (let index = start; index < end; index++) {
		const row = rows[index]!;
		// formatRow's leading spacer is the card's one-cell gutter; inside the
		// box the border padding supplies that cell.
		const content = tree.formatRow(row, showCursor && index === tree.cursor, undefined, innerWidth + 1).slice(1);
		const pad = " ".repeat(Math.max(0, innerWidth - visibleWidth(content)));
		lines.push(`${dim("│")} ${content}${pad} ${dim("│")}`);
	}
	lines.push(dim(`└${"─".repeat(Math.max(0, width - 2))}┘`));
	return lines;
}

export class TreeSelectView implements Component {
	readonly focusable = true;
	readonly #options: TreeSelectViewOptions;
	readonly #onAnswer: (selected: string[]) => void;
	readonly #selected = new Set<string>();
	readonly #tree: FoldableTree;
	readonly #nodes = new Map<string, TreeNode>();
	readonly #groupLeaves = new Map<string, string[]>();

	constructor(options: TreeSelectViewOptions, onAnswer: (selected: string[]) => void) {
		this.#options = options;
		this.#onAnswer = onAnswer;
		this.#tree = new FoldableTree(options.roots);
		const index = (nodes: TreeNode[]): void => {
			for (const node of nodes) {
				this.#nodes.set(node.id, node);
				if (node.kind === "group") {
					index(node.children);
					this.#groupLeaves.set(node.id, node.children.flatMap(child => this.#leafIds(child)));
				}
			}
		};
		index(options.roots);
		for (const id of options.selected) {
			const node = this.#nodes.get(id);
			if (node?.kind === "leaf") this.#selected.add(id);
			else if (node?.kind === "group") {
				for (const leaf of this.#groupLeaves.get(id) ?? []) this.#selected.add(leaf);
			}
		}
	}

	handleInput(data: string): void {
		const kb = getKeybindings();
		const rows = this.#tree.visibleRows();
		if (rows.length === 0) return;
		this.#tree.clamp(rows);
		if (kb.matches(data, "tui.select.up")) {
			this.#tree.moveUp(rows, true);
			return;
		}
		if (kb.matches(data, "tui.select.down")) {
			this.#tree.moveDown(rows, true);
			return;
		}
		if (kb.matches(data, "tui.editor.cursorLeft")) {
			this.#tree.collapseOrParent(rows);
			return;
		}
		if (kb.matches(data, "tui.editor.cursorRight")) {
			this.#tree.expandOrChild(rows);
			return;
		}
		const row = rows[this.#tree.cursor];
		if (row === undefined) return;
		if (data === " ") {
			this.#toggle(row.node);
			return;
		}
		if (kb.matches(data, "tui.select.confirm")) this.#onAnswer(this.#selectedRanges());
	}

	invalidate(): void {}

	render(width: number): string[] {
		const rows = this.#tree.visibleRows();
		this.#tree.clamp(rows);
		this.#tree.keepCursorVisible(rows.length);
		const rule = dim("─".repeat(Math.max(1, width)));
		const lines: string[] = [rule, ` ${this.#options.title}`];
		if (this.#options.streamLabel !== undefined) lines.push(dim(` from subagent: ${this.#options.streamLabel}`));
		if (this.#options.detail !== undefined) {
			for (const detail of this.#options.detail.split("\n")) lines.push(dim(` ${detail}`));
		}
		const start = this.#tree.viewportStart;
		const end = Math.min(start + TREE_SELECT_VIEWPORT_ROWS, rows.length);
		for (let index = start; index < end; index++) {
			const row = rows[index]!;
			lines.push(this.#tree.formatRow(row, index === this.#tree.cursor, this.#mark(row), width));
		}
		const cursor = this.#tree.cursor;
		const status = ` (${cursor + 1}/${rows.length}) · ${this.#selected.size} ${this.#selected.size === 1 ? "leaf" : "leaves"} selected · ↑/↓ move · ←/→ fold · space toggles · enter sends`;
		lines.push(truncateToWidth(dim(status), width));
		lines.push(rule);
		return lines;
	}

	#mark(row: TreeRow): string {
		const state = row.node.kind === "leaf"
			? this.#selected.has(row.node.id) ? "selected" : "unselected"
			: this.#groupState(row.node.id);
		return state === "selected" ? "[×]" : state === "indeterminate" ? "[~]" : "[ ]";
	}

	#leafIds(node: TreeNode): string[] {
		if (node.kind === "leaf") return [node.id];
		const cached = this.#groupLeaves.get(node.id);
		if (cached !== undefined) return cached;
		const leaves = node.children.flatMap(child => this.#leafIds(child));
		this.#groupLeaves.set(node.id, leaves);
		return leaves;
	}

	#groupState(id: string): GroupState {
		const leaves = this.#groupLeaves.get(id) ?? [];
		const selected = leaves.reduce((count, leaf) => count + (this.#selected.has(leaf) ? 1 : 0), 0);
		if (selected === leaves.length) return "selected";
		return selected === 0 ? "unselected" : "indeterminate";
	}

	#toggle(node: TreeNode): void {
		if (node.kind === "leaf") {
			if (this.#selected.has(node.id)) this.#selected.delete(node.id);
			else this.#selected.add(node.id);
			return;
		}
		const leaves = this.#groupLeaves.get(node.id) ?? [];
		const select = this.#groupState(node.id) !== "selected";
		for (const leaf of leaves) {
			if (select) this.#selected.add(leaf);
			else this.#selected.delete(leaf);
		}
	}

	/** A fully selected group is its range; a partial one recursively emits
	 *  whichever descendant ranges are needed. No expanded answer is emitted. */
	#selectedRanges(): string[] {
		const ranges = (node: TreeNode): string[] => {
			if (node.kind === "leaf") return this.#selected.has(node.id) ? [node.id] : [];
			if (this.#groupState(node.id) === "selected") return [node.id];
			return node.children.flatMap(ranges);
		};
		return this.#options.roots.flatMap(ranges);
	}
}
