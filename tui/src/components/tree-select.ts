/**
 * Generic native:tree_select interaction view. Unlike TreeCardView (the
 * session rewind surface), this owns a leaf-selection set over wire-provided
 * nodes. Groups are ranges and derived tri-state rows, never independently
 * selectable entities.
 *
 * ↑/↓ move through visible rows, ← collapses or walks to the parent, →
 * expands or walks to the first child, space toggles the whole subtree
 * (including hidden descendants), and enter submits maximally compressed
 * selected ranges. Expansion is frontend-local and all groups start expanded.
 */

import { getKeybindings, truncateToWidth, type Component } from "@earendil-works/pi-tui";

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

interface VisibleRow {
	node: TreeNode;
	parent: string | undefined;
	/** Whether each ancestor has a following sibling, root first. */
	ancestorHasNext: boolean[];
	isLast: boolean;
}

export class TreeSelectView implements Component {
	readonly focusable = true;
	readonly #options: TreeSelectViewOptions;
	readonly #onAnswer: (selected: string[]) => void;
	readonly #selected = new Set<string>();
	readonly #expanded = new Set<string>();
	readonly #nodes = new Map<string, TreeNode>();
	readonly #groupLeaves = new Map<string, string[]>();
	#cursor = 0;
	#viewportStart = 0;

	constructor(options: TreeSelectViewOptions, onAnswer: (selected: string[]) => void) {
		this.#options = options;
		this.#onAnswer = onAnswer;
		const index = (nodes: TreeNode[], parent: string | undefined): void => {
			for (const node of nodes) {
				this.#nodes.set(node.id, node);
				if (node.kind === "group") {
					this.#expanded.add(node.id);
					index(node.children, node.id);
					this.#groupLeaves.set(node.id, node.children.flatMap(child => this.#leafIds(child)));
				}
			}
		};
		index(options.roots, undefined);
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
		const rows = this.#visibleRows();
		if (rows.length === 0) return;
		this.#cursor = Math.min(this.#cursor, rows.length - 1);
		if (kb.matches(data, "tui.select.up")) {
			this.#cursor = this.#cursor === 0 ? rows.length - 1 : this.#cursor - 1;
			this.#keepCursorVisible(rows.length);
			return;
		}
		if (kb.matches(data, "tui.select.down")) {
			this.#cursor = this.#cursor === rows.length - 1 ? 0 : this.#cursor + 1;
			this.#keepCursorVisible(rows.length);
			return;
		}
		const row = rows[this.#cursor]!;
		if (kb.matches(data, "tui.editor.cursorLeft")) {
			if (row.node.kind === "group" && this.#expanded.has(row.node.id)) {
				this.#expanded.delete(row.node.id);
			} else if (row.parent !== undefined) {
				const parentIndex = rows.findIndex(candidate => candidate.node.id === row.parent);
				if (parentIndex >= 0) this.#cursor = parentIndex;
			}
			this.#keepCursorVisible(this.#visibleRows().length);
			return;
		}
		if (kb.matches(data, "tui.editor.cursorRight")) {
			if (row.node.kind === "group") {
				if (!this.#expanded.has(row.node.id)) this.#expanded.add(row.node.id);
				else this.#cursor += 1; // an expanded group's first child is next
			}
			this.#keepCursorVisible(this.#visibleRows().length);
			return;
		}
		if (data === " ") {
			this.#toggle(row.node);
			return;
		}
		if (kb.matches(data, "tui.select.confirm")) this.#onAnswer(this.#selectedRanges());
	}

	invalidate(): void {}

	render(width: number): string[] {
		const rows = this.#visibleRows();
		this.#cursor = Math.min(this.#cursor, rows.length - 1);
		this.#keepCursorVisible(rows.length);
		const rule = dim("─".repeat(Math.max(1, width)));
		const lines: string[] = [rule, ` ${this.#options.title}`];
		if (this.#options.streamLabel !== undefined) lines.push(dim(` from subagent: ${this.#options.streamLabel}`));
		if (this.#options.detail !== undefined) {
			for (const detail of this.#options.detail.split("\n")) lines.push(dim(` ${detail}`));
		}
		const end = Math.min(this.#viewportStart + TREE_SELECT_VIEWPORT_ROWS, rows.length);
		for (let index = this.#viewportStart; index < end; index++) {
			lines.push(truncateToWidth(this.#row(rows[index]!, index === this.#cursor), width));
		}
		const status = ` (${this.#cursor + 1}/${rows.length}) · ${this.#selected.size} ${this.#selected.size === 1 ? "leaf" : "leaves"} selected · ↑/↓ move · ←/→ fold · space toggles · enter sends`;
		lines.push(truncateToWidth(dim(status), width));
		lines.push(rule);
		return lines;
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

	#visibleRows(): VisibleRow[] {
		const rows: VisibleRow[] = [];
		const walk = (nodes: TreeNode[], parent: string | undefined, ancestors: boolean[]): void => {
			for (const [index, node] of nodes.entries()) {
				const isLast = index === nodes.length - 1;
				rows.push({ node, parent, ancestorHasNext: ancestors, isLast });
				if (node.kind === "group" && this.#expanded.has(node.id)) {
					walk(node.children, node.id, [...ancestors, !isLast]);
				}
			}
		};
		walk(this.#options.roots, undefined, []);
		return rows;
	}

	#keepCursorVisible(rowCount: number): void {
		this.#viewportStart = Math.min(this.#viewportStart, Math.max(0, rowCount - TREE_SELECT_VIEWPORT_ROWS));
		if (this.#cursor < this.#viewportStart) this.#viewportStart = this.#cursor;
		else if (this.#cursor >= this.#viewportStart + TREE_SELECT_VIEWPORT_ROWS) {
			this.#viewportStart = this.#cursor - TREE_SELECT_VIEWPORT_ROWS + 1;
		}
	}

	#row(row: VisibleRow, cursor: boolean): string {
		const prefix = row.ancestorHasNext
			.slice(1)
			.map(hasNext => (hasNext ? "│  " : "   "))
			.join("") + (row.ancestorHasNext.length > 0 ? `${row.isLast ? "└" : "├"}─ ` : "");
		const state = row.node.kind === "leaf"
			? this.#selected.has(row.node.id) ? "selected" : "unselected"
			: this.#groupState(row.node.id);
		const mark = state === "selected" ? "[×]" : state === "indeterminate" ? "[~]" : "[ ]";
		const expansion = row.node.kind === "group" ? (this.#expanded.has(row.node.id) ? "▾ " : "▸ ") : "  ";
		const label = singleLine(row.node.label);
		const detail = row.node.detail === undefined ? "" : dim(` — ${singleLine(row.node.detail)}`);
		return ` ${cursor ? "❯ " : "  "}${dim(prefix)}${mark} ${expansion}${label}${detail}`;
	}
}
